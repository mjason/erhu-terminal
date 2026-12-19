#[cfg(target_os = "wasi")]
mod actions;
#[cfg(target_os = "wasi")]
mod launcher;
#[cfg(target_os = "wasi")]
mod sizes;

fn main() {
    #[cfg(target_os = "wasi")]
    launcher::start();
}
