use super::*;
use std::io::{BufRead, BufReader};

fn score(path: &str, needle: &str) -> Option<usize> {
    let path = path.to_lowercase();
    let name = path.rsplit('/').next()?;
    let mut rank = if name.starts_with(needle) {
        0
    } else if name.contains(needle) {
        100
    } else if path.contains(needle) {
        200
    } else {
        300
    };
    let mut rest = path.as_str();
    for c in needle.chars().filter(|c| !c.is_whitespace()) {
        let i = rest.find(c)?;
        if rank >= 300 {
            rank += i;
        }
        rest = &rest[i + c.len_utf8()..];
    }
    Some(rank + path.len().min(99))
}

fn hit(path: &str, line: usize, text: &str, offset: usize) -> Value {
    let start = text.floor_char_boundary(offset.min(text.len()).saturating_sub(90));
    json!({"path":path,"line":line,"text":text[start..].trim().chars().take(260).collect::<String>()})
}

fn valid(s: &str) -> bool {
    s.len() <= 4096
        && !s.is_empty()
        && !s.starts_with('/')
        && !s
            .split('/')
            .any(|t| t == ".." || t.eq_ignore_ascii_case(".git"))
}

pub(super) fn find(root: &Path, grep: bool, v: &Value) -> Result<Value> {
    let query = string(v, "query")?;
    ensure!(
        query.len() <= 512 && !query.contains(['\n', '\r']),
        "Invalid query"
    );
    let include = v["ignored"] == true;
    let sensitive = v["sensitive"] == true;
    let mut cmd = Command::new("rg");
    cmd.current_dir(root).args([
        "--no-config",
        "--hidden",
        "--glob",
        "!.git",
        "--glob",
        "!**/.git/**",
        "--threads",
        "2",
    ]);
    if include {
        cmd.arg("--no-ignore");
    }
    if grep {
        cmd.args([
            "--json",
            "--no-messages",
            "--fixed-strings",
            "--max-filesize",
            "8M",
            if sensitive {
                "--case-sensitive"
            } else {
                "--ignore-case"
            },
            "--",
            query,
            ".",
        ]);
    } else {
        cmd.args(["--files", "-0", "."]);
    }
    let mut matches = Vec::new();
    let mut ranked = Vec::new();
    let needle = query.to_lowercase();
    let mut capped = false;
    let mut push = |path: &str| {
        if valid(path)
            && let Some(rank) = score(path, &needle)
        {
            ranked.push((rank, path.to_owned()));
            if ranked.len() >= 512 {
                ranked.sort_unstable();
                ranked.truncate(128);
            }
        }
    };
    match cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
    {
        Ok(mut child) => {
            let mut stream = BufReader::new(child.stdout.take().unwrap().take(64 * 1024 * 1024));
            let mut buf = Vec::new();
            let result = (|| -> Result<()> {
                loop {
                    buf.clear();
                    if stream.read_until(if grep { b'\n' } else { 0 }, &mut buf)? == 0 {
                        break;
                    }
                    if !grep {
                        if let Ok(s) = std::str::from_utf8(&buf) {
                            push(s.trim_end_matches('\0').trim_start_matches("./"));
                        }
                        continue;
                    }
                    let Ok(row) = serde_json::from_slice::<Value>(&buf) else {
                        continue;
                    };
                    if row["type"] != "match" {
                        continue;
                    }
                    let d = &row["data"];
                    if let (Some(path), Some(line), Some(text)) = (
                        d["path"]["text"].as_str(),
                        d["line_number"].as_u64(),
                        d["lines"]["text"].as_str(),
                    ) {
                        let name = path.strip_prefix("./").unwrap_or(path);
                        if valid(name) {
                            matches.push(hit(
                                name,
                                line as usize,
                                text,
                                d["submatches"][0]["start"].as_u64().unwrap_or(0) as usize,
                            ));
                        }
                    }
                    if matches.len() == 200 {
                        capped = true;
                        break;
                    }
                }
                Ok(())
            })();
            capped |= stream.get_ref().limit() == 0;
            if capped || result.is_err() {
                let _ = child.kill();
            }
            let status = child.wait()?;
            result?;
            ensure!(
                capped || matches!(status.code(), Some(0 | 1)) || !matches.is_empty(),
                "Search failed"
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Some minimal service installations have git, but no ripgrep.
            let mut list = git(root);
            list.args(["ls-files", "-z", "--cached", "--others"]);
            if !include {
                list.arg("--exclude-standard");
            }
            let names =
                output(&mut list).context("Install ripgrep on the server to search this folder")?;
            let mut budget = 64 * 1024 * 1024;
            for name in names
                .split(|b| *b == 0)
                .filter_map(|s| std::str::from_utf8(s).ok())
                .filter(|s| valid(s))
            {
                if !grep {
                    push(name);
                    continue;
                }
                let Ok(path) = checked(root, name) else {
                    continue;
                };
                if !path.is_file() || path.metadata()?.len() > 8 << 20 {
                    continue;
                }
                let Ok(data) = read(&path) else { continue };
                if data.len() > budget {
                    capped = true;
                    break;
                }
                budget -= data.len();
                let Ok(text) = std::str::from_utf8(&data) else {
                    continue;
                };
                for (i, line) in text.lines().enumerate() {
                    if let Some(start) = if sensitive {
                        line.find(query)
                    } else {
                        line.to_lowercase().find(&needle)
                    } {
                        matches.push(hit(name, i + 1, line, start));
                        if matches.len() == 200 {
                            capped = true;
                            break;
                        }
                    }
                }
                if capped {
                    break;
                }
            }
        }
        Err(e) => return Err(e.into()),
    }
    ranked.sort_unstable();
    capped |= ranked.len() > 100;
    matches.extend(
        ranked
            .into_iter()
            .take(100)
            .map(|(_, path)| json!({"path":path})),
    );
    Ok(json!({"items":matches,"limited":capped}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_fuzzy_literal_grep_and_ignored() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = dir.path();
        output(git(p).args(["init", "-q"]))?;
        fs::create_dir(p.join("远端"))?;
        fs::write(p.join("远端/ReportView.swift"), "one\nlet 变量 = a.*b\n")?;
        fs::write(p.join(".gitignore"), "ignored.txt\n")?;
        fs::write(p.join("ignored.txt"), "a.*b")?;
        let quick = find(p, false, &json!({"query":"远 rv.s"}))?;
        assert_eq!(quick["items"][0]["path"], "远端/ReportView.swift");
        let grep = find(p, true, &json!({"query":"a.*b"}))?;
        assert_eq!(grep["items"].as_array().unwrap().len(), 1);
        assert_eq!(grep["items"][0]["line"], 2);
        assert_eq!(
            find(p, true, &json!({"query":"a.*b","ignored":true}))?["items"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(find(p, true, &json!({"query":"\n"})).is_err());
        Ok(())
    }
}
