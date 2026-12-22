//! Windows: DXGI 화면 복제, Media Foundation 하드웨어 코덱, D3D11, SendInput
mod capture;
mod codec;
mod gpu;
mod input;
mod render;
mod sys;
pub use capture::Capture;
pub use codec::{Decoder, Encoder, Picture};
pub use input::{Injector, grab_keys, install_key_hook};
pub use render::Renderer;
pub use sys::*;
