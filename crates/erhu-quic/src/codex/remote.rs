use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use erhu_protocol::{Kind, MAX_PAYLOAD};
use quinn::{RecvStream, SendStream};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

use super::{
    Connection, Control, Manager, ThreadBusy,
    journal::Cursor,
    result_thread,
    rpc::{MAX_MESSAGE, ResponseTooLarge},
    thread_id,
};
use crate::stream;

pub(crate) async fn serve(
    manager: Manager,
    mut send: SendStream,
    mut recv: RecvStream,
) -> Result<()> {
    let app = match manager.start(None).await {
        Ok(app) => app,
        Err(error) => {
            stream::send(&mut send, Kind::Error, error.to_string().as_bytes()).await?;
            send.finish()?;
            return Ok(());
        }
    };
    stream::prioritize_interactive(&send)?;
    let events = app.rpc.listen();
    stream::send(&mut send, Kind::Ready, &[]).await?;
    let (requests, incoming) = mpsc::channel(8);
    // Keep the frame parser outside the event loop so a notification can't
    // cancel a partial frame read.
    tokio::select! {
        result = read(&mut recv, requests) => result,
        result = handle(app, send, incoming, events) => result,
    }
}

async fn read(recv: &mut RecvStream, requests: mpsc::Sender<Value>) -> Result<()> {
    let mut frame = [0; MAX_PAYLOAD];
    let mut line = Vec::new();
    loop {
        let (kind, bytes) = stream::receive(recv, &mut frame).await?;
        if kind == Kind::Detach && bytes.is_empty() {
            return Ok(());
        }
        ensure!(kind == Kind::CodexData, "unexpected Codex stream frame");
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let newline = remaining.iter().position(|&byte| byte == b'\n');
            let end = newline.unwrap_or(remaining.len());
            ensure!(
                line.len() + end <= MAX_MESSAGE,
                "Codex message exceeds size limit"
            );
            line.extend_from_slice(&remaining[..end]);
            let Some(_) = newline else { break };
            let message = serde_json::from_slice(&line).context("invalid Codex stream JSON")?;
            line.clear();
            if requests.send(message).await.is_err() {
                return Ok(());
            }
            remaining = &remaining[end + 1..];
        }
    }
}

async fn handle(
    app: Connection,
    mut send: SendStream,
    mut requests: mpsc::Receiver<Value>,
    mut events: broadcast::Receiver<std::sync::Arc<Value>>,
) -> Result<()> {
    let mut controller: Option<Control> = None;
    let mut delivered = 0;
    loop {
        tokio::select! {
            request = requests.recv() => {
                let Some(request) = request else { break };
                let id = request["id"].as_u64().context("Codex request requires an integer ID")?;
                let result = request_result(&app, &mut controller, &mut delivered, request).await;
                let response = match result {
                    Ok(result) => json!({"id":id,"result":result}),
                    Err(error) => {
                        let code = if error.is::<ThreadBusy>() {
                            "thread_busy"
                        } else if error.is::<ResponseTooLarge>() {
                            "response_too_large"
                        } else {
                            "request_failed"
                        };
                        json!({"id":id,"error":{"code":code,"message":format!("{error:#}")}})
                    }
                };
                write(&mut send, &response).await?;
            }
            event = events.recv() => match event {
                Ok(event) if event["method"] == "erhu/serverClosed" => {
                    write(&mut send, &event).await?;
                    break;
                }
                Ok(event) => {
                    if controller.as_ref().is_some_and(|lease| thread_id(&event) == Some(&lease.thread))
                        && let Some(seq) = event["seq"].as_u64()
                        && seq > delivered
                    {
                        write(&mut send, &event).await?;
                        delivered = seq;
                        if event["method"] == "erhu/resyncRequired" {
                            break;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    write(&mut send, &json!({"method":"erhu/resyncRequired"})).await?;
                    break;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }
    send.finish()?;
    Ok(())
}

async fn request_result(
    app: &Connection,
    controller: &mut Option<Control>,
    delivered: &mut u64,
    request: Value,
) -> Result<Value> {
    let method = request["method"].as_str().context("missing Codex method")?;
    let mut params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    ensure!(params.is_object(), "Codex params must be an object");
    match method {
        "thread/list" => return app.rpc.call(method, params).await,
        "erhu/create" => {
            let cwd = params["cwd"].as_str().context("cwd is required")?;
            let result = app.start_thread(Path::new(cwd)).await?;
            let thread = result_thread(&result)?;
            *controller = Some(app.claim(thread)?);
            let thread = &controller.as_ref().unwrap().thread;
            return Ok(attachment(app, thread, result, None, delivered));
        }
        "erhu/attach" => {
            let thread = params["threadId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .context("threadId is required")?;
            let after: Option<Cursor> = params
                .get("after")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .context("invalid event cursor")?;
            let next = if controller
                .as_ref()
                .is_some_and(|lease| lease.thread == thread)
            {
                None
            } else {
                Some(app.claim(thread)?)
            };
            let result = app.resume(thread).await?;
            if let Some(next) = next {
                *controller = Some(next);
            }
            return Ok(attachment(app, thread, result, after.as_ref(), delivered));
        }
        _ => {}
    }
    let thread = &controller
        .as_ref()
        .context("attach to a Codex thread first")?
        .thread;
    params["threadId"] = json!(thread);
    match method {
        "thread/read" | "thread/turns/list" | "thread/items/list" => {
            app.rpc.call(method, params).await
        }
        "turn/start" => {
            let input = params
                .get("input")
                .filter(|value| value.is_array())
                .context("input must be an array")?;
            app.rpc
                .call(method, json!({"threadId":thread,"input":input}))
                .await
        }
        "turn/interrupt" => {
            let turn = params["turnId"].as_str().context("turnId is required")?;
            app.rpc
                .call(method, json!({"threadId":thread,"turnId":turn}))
                .await
        }
        "erhu/reply" => {
            let id = params.get("requestId").context("requestId is required")?;
            let result = params
                .get("result")
                .filter(|value| value.is_object())
                .context("approval result is required")?;
            app.rpc.resolve(thread, id, result.clone()).await?;
            Ok(json!({}))
        }
        _ => bail!("unsupported Codex method {method}"),
    }
}

fn attachment(
    app: &Connection,
    thread: &str,
    result: Value,
    after: Option<&Cursor>,
    delivered: &mut u64,
) -> Value {
    let (cursor, events, history_required) = app.rpc.replay(thread, after);
    *delivered = cursor.seq;
    let history_required = history_required || result["historyTruncated"] == true;
    json!({
        "session":result,
        "pending":app.rpc.approvals(thread),
        "cursor":cursor,
        "events":events,
        "historyRequired":history_required
    })
}

async fn write(send: &mut SendStream, value: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    if line.len() > MAX_MESSAGE {
        ensure!(
            value.get("method").is_none(),
            "Codex event exceeds size limit"
        );
        line = serde_json::to_vec(&json!({"id":value["id"],"error":{
            "code":"response_too_large",
            "message":"Codex response exceeds the Erhu stream limit; request a smaller page"
        }}))?;
    }
    line.push(b'\n');
    timeout(Duration::from_secs(10), async {
        for chunk in line.chunks(MAX_PAYLOAD) {
            stream::send(send, Kind::CodexData, chunk).await?;
        }
        Ok(())
    })
    .await
    .context("Codex stream write timed out")?
}
