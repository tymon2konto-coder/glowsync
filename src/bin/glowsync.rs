//! GlowSync: ambient screen-sync lighting for Robobloq SyncLight USB strips.
//!
//! * `glowsync` starts the settings window and the tray icon.
//! * `glowsync --headless --seconds N` runs screen sync without a window and
//!   prints statistics; useful for scripts and timing checks.
//! * `glowsync --off` sends a black frame and exits.

// Release builds use the Windows GUI subsystem, so no console window opens.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use glowsync::config::{Config, default_config_path};
use glowsync::engine::{Control, Engine, OutputMode};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "glowsync", version, about = "Colour-calibrated, low-latency screen sync for Robobloq SyncLight USB LED strips")]
struct Cli {
    /// Path to the TOML config file (default: glowsync.toml next to the exe)
    #[arg(long)]
    config: Option<PathBuf>,
    /// Run without a window: screen sync for --seconds, then exit
    #[arg(long)]
    headless: bool,
    /// Duration for --headless, seconds (0 = until Ctrl+C)
    #[arg(long, default_value_t = 0.0)]
    seconds: f64,
    /// Turn the strip off (black frame) and exit
    #[arg(long)]
    off: bool,
    /// Start in these modes instead of screen sync, e.g. --solid 255,255,255
    #[arg(long, value_delimiter = ',', num_args = 3)]
    solid: Option<Vec<u8>>,
    /// Show the LED layout test pattern instead of the screen (headless mode)
    #[arg(long)]
    test_pattern: bool,
    /// Start hidden in the system tray (used by the Windows startup entry)
    #[arg(long)]
    minimized: bool,
}

/// Release builds have no console of their own. When started from a terminal
/// (for example `--headless`), attach to that terminal so output still shows.
#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console() {
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    use windows::core::w;
    fn valid(h: Option<HANDLE>) -> bool {
        h.is_some_and(|h| !h.0.is_null() && h.0 as isize != -1)
    }
    unsafe {
        // Pipes and file redirection are already inherited: keep them.
        let out = GetStdHandle(STD_OUTPUT_HANDLE).ok();
        let err = GetStdHandle(STD_ERROR_HANDLE).ok();
        if valid(out) && valid(err) {
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            return;
        }
        // Rust writes to the handles from GetStdHandle, so point them at CONOUT$.
        if let Ok(h) = CreateFileW(
            w!("CONOUT$"),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        ) {
            if !valid(out) {
                let _ = SetStdHandle(STD_OUTPUT_HANDLE, h);
            }
            if !valid(err) {
                let _ = SetStdHandle(STD_ERROR_HANDLE, h);
            }
        }
    }
}

#[cfg(not(all(windows, not(debug_assertions))))]
fn attach_parent_console() {}

fn main() -> Result<()> {
    attach_parent_console();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with_target(false)
        .init();
    let cli = Cli::parse();
    let path = cli.config.clone().unwrap_or_else(default_config_path);
    let mut cfg = Config::load_or_create(&path)?;

    if cli.off {
        let engine = Engine::start(cfg, path)?;
        engine.set_control(Control { output: OutputMode::Off, test_pattern: false, paused: false });
        // Wait until the device is open, then give the sender time to write black.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !engine.stats.connected.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(300));
        engine.stop();
        return Ok(());
    }

    if cli.headless {
        let output = match &cli.solid {
            Some(v) if v.len() == 3 => OutputMode::Static([v[0], v[1], v[2]]),
            Some(_) => anyhow::bail!("--solid needs three values, e.g. --solid 255,128,0"),
            None => OutputMode::Sync,
        };
        let engine = Engine::start(cfg, path)?;
        engine.set_control(Control { output, test_pattern: cli.test_pattern, paused: false });
        let start = Instant::now();
        let st = &engine.stats;
        loop {
            std::thread::sleep(Duration::from_millis(100));
            let elapsed = start.elapsed().as_secs_f64();
            if cli.seconds > 0.0 && elapsed >= cli.seconds {
                break;
            }
            if ((elapsed * 10.0) as u64) % 10 == 0 {
                let err = st.last_error.lock().unwrap().clone();
                println!(
                    "t={elapsed:5.1}s connected={} leds={} capture={:.1}fps usb={:.1}fps latency={:.2}ms age={:.2}ms process={:.3}ms write={:.2}ms sent={} skipped={} dropped={} {}",
                    st.connected.load(Ordering::Relaxed),
                    st.led_count.load(Ordering::Acquire),
                    st.captured_fps.load(Ordering::Relaxed) as f32 / 1000.0,
                    st.sent_fps.load(Ordering::Relaxed) as f32 / 1000.0,
                    st.latency_us.load(Ordering::Relaxed) as f32 / 1000.0,
                    st.frame_age_us.load(Ordering::Relaxed) as f32 / 1000.0,
                    st.process_us.load(Ordering::Relaxed) as f32 / 1000.0,
                    st.write_us.load(Ordering::Relaxed) as f32 / 1000.0,
                    st.frames_sent.load(Ordering::Relaxed),
                    st.frames_skipped.load(Ordering::Relaxed),
                    st.frames_dropped.load(Ordering::Relaxed),
                    err.map(|e| format!("| {e}")).unwrap_or_default()
                );
            }
        }
        engine.stop();
        return Ok(());
    }

    // Windowed mode: make sure the config file exists on disk before the UI edits it.
    cfg.sanitize();
    cfg.save(&path).ok();
    let engine = Engine::start(cfg, path)?;
    if let Err(e) = glowsync::ui::run(std::sync::Arc::clone(&engine), cli.minimized) {
        anyhow::bail!("UI error: {e}");
    }
    engine.stop();
    Ok(())
}
