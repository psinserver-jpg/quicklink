//! macOS: ScreenCaptureKit, VideoToolbox, Metal, CGEvent
mod capture;
mod codec;
mod input;
mod lang;
mod render;
mod sys;
pub use capture::Capture;
pub use codec::{Decoder, Encoder, Picture};
pub use input::Injector;
pub use render::Renderer;
pub use sys::*;

/// 프레임워크 객체를 다른 스레드로 옮길 때 쓰는 껍데기. 스레드에 묶이지 않는 객체에만 쓴다.
pub(crate) struct Shared<T>(pub T);
unsafe impl<T> Send for Shared<T> {}
unsafe impl<T> Sync for Shared<T> {}
pub use lang::*;
