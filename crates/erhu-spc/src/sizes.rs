pub const WIDTH: usize = 54;
pub const MAX_ITEMS: usize = 7;

pub fn height(items: usize) -> usize {
    items.clamp(1, MAX_ITEMS) + 8
}
