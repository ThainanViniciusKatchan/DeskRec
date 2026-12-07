#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod ui;

slint::include_modules!();

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    ui::run()
}
