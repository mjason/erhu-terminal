#[cfg(target_os = "wasi")]
mod menu;

fn main() {
    #[cfg(target_os = "wasi")]
    menu::start();
}
