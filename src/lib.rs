//! Núcleo do DeskRec sem UI: configuração, captura, encoder FFmpeg e pipeline.
//!
//! A UI (`src/ui`) consome `capture` + `pipeline`; nada aqui depende do Slint.

pub mod audio;
pub mod camera;
pub mod capture;
pub mod config;
pub mod encoder;
pub mod overlay;
pub mod pipeline;
pub mod preview;
pub mod settings;
pub mod shell;
