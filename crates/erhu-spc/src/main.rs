#[cfg(target_os = "wasi")]
mod actions;
#[cfg(any(target_os = "wasi", test))]
mod descriptions;
#[cfg(any(target_os = "wasi", test))]
mod sizes;
#[cfg(any(target_os = "wasi", test))]
mod tui;

#[cfg(target_os = "wasi")]
mod input_method;
#[cfg(target_os = "wasi")]
mod menu;

fn main() {
    #[cfg(target_os = "wasi")]
    menu::start();
}
