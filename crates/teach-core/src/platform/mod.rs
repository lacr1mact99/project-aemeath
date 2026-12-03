pub mod uia;
pub mod hooks;
pub mod input;
pub mod capture;
pub mod ocr;
pub mod window;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
