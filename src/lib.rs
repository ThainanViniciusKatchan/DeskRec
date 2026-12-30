#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Núcleo do DeskRec sem UI: configuração, captura, encoder FFmpeg e pipeline.
//!
//! A UI (`src/ui`) consome `capture` + `pipeline`; nada aqui depende do Slint.

pub mod audio;
pub mod camera;
pub mod capture;
pub mod config;
pub mod encoder;
pub mod face_tracker;
pub mod hotkeys;
pub mod memory;
pub mod metrics;
pub mod overlay;
pub mod pipeline;
pub mod preview;
pub mod segmentation;
pub mod settings;
pub mod shell;
pub mod subtitles;
pub mod vertical;
