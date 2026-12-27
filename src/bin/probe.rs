//! Hardware probe and validation tool for the Robobloq SyncLight controller.
//!
//! Run `probe info` first: it only sends readDeviceInfo (safe, no LED change).
//! The other commands change the LEDs for a few seconds and then go dark.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use glowsync::device::{self, DeviceHandle};
use glowsync::protocol::{self, DeviceInfo};
use hidapi::HidApi;

#[derive(Parser)]
#[command(name = "probe", about = "Probe and validate a Robobloq SyncLight USB controller")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum FrameKind {
    /// One record per LED: [i, R, G, B, i]
    PerLed,
    /// Equal neighbours collapsed: [first, R, G, B, last]
    Merged,
}

#[derive(Subcommand)]
enum Command {
    /// List Robobloq HID interfaces on this PC
    List,
    /// Read device info (0x82): LED count, screen size, firmware, brightness
    Info {
        /// Print the raw reply bytes as hex
        #[arg(long)]
        raw: bool,
    },
    /// Show one solid colour for a few seconds
    Solid {
        r: u8,
        g: u8,
        b: u8,
        #[arg(long, default_value_t = 3.0)]
        seconds: f64,
    },
    /// Send per-LED frames as fast as possible and report timing
    Bench {
        #[arg(long, default_value_t = 90)]
        frames: u32,
        #[arg(long, value_enum, default_value_t = FrameKind::PerLed)]
        kind: FrameKind,
        /// Delay between continuation reports of one frame
        #[arg(long, default_value_t = 0)]
        inter_report_delay_us: u64,
    },
    /// Show a range-record pattern: 1..5 red, 6..10 green, rest blue
    Ranges,
    /// Show a per-LED gradient for three seconds (tests full-size frames)
    Gradient {
        #[arg(long, default_value_t = 3.0)]
        seconds: f64,
    },
    /// Measure write time of a frame with and without inter-report delay
    Pacing {
        #[arg(long, default_value_t = 60)]
        frames: u32,
    },
    /// Turn the strip off (black frame)
    Off,
}

fn open() -> Result<(HidApi, DeviceHandle)> {
    let api = HidApi::new().context("cannot initialise HID API")?;
    let devices = device::enumerate(&api);
    let chosen = device::pick_lighting_interface(&devices)
        .context("no Robobloq lighting interface (1A86:FE07, usage page 0xFF00) found")?;
    let handle = DeviceHandle::open(&api, chosen)?;
    Ok((api, handle))
}

fn query_info(handle: &mut DeviceHandle) -> Result<DeviceInfo> {
    handle.query_device_info().context("readDeviceInfo failed")
}

fn print_info(info: &DeviceInfo) {
    println!("model id      : 0x{:04x} (byte 7 = 0x{:02x})", info.model, info.model_byte);
    println!("screen size   : {} inch", info.size_inch);
    println!("LED count     : {}", info.led_count);
    println!("firmware      : {}.{}.{}", info.firmware.0, info.firmware.1, info.firmware.2);
    println!("brightness    : {} (0x{:02x})", info.brightness, info.brightness);
    println!(
        "uuid          : {}",
        info.uuid.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
    );
}

fn wait_then_off(handle: &mut DeviceHandle, led_count: u16, seconds: f64) -> Result<()> {
    std::thread::sleep(Duration::from_secs_f64(seconds));
    handle.send_solid([0, 0, 0], led_count)?;
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::List => {
            let api = HidApi::new()?;
            let devices = device::enumerate(&api);
            if devices.is_empty() {
                println!("no 1A86:FE07 HID interfaces found");
            }
            for d in &devices {
                println!(
                    "iface {}  usage page 0x{:04x} usage 0x{:04x}  lighting={}  maker={:?} product={:?} serial={:?}",
                    d.interface_number,
                    d.usage_page,
                    d.usage,
                    d.is_lighting_interface(),
                    d.manufacturer,
                    d.product,
                    d.serial
                );
            }
            Ok(())
        }
        Command::Info { raw } => {
            let (_api, mut handle) = open()?;
            if raw {
                let id = 200u8;
                let frame = protocol::read_device_info_frame(id);
                handle.send_raw(&frame)?;
                let mut buf = [0u8; 64];
                for _ in 0..4 {
                    let n = handle.read_reply(&mut buf, 300)?;
                    if n == 0 {
                        println!("no more replies");
                        break;
                    }
                    let hex: Vec<String> = buf[..n].iter().map(|b| format!("{b:02x}")).collect();
                    println!("reply ({n} bytes): {}", hex.join(" "));
                    if buf[..n].windows(2).any(|w| w == b"\x52\x42") && buf[4] == protocol::CMD_READ_DEVICE_INFO {
                        break;
                    }
                }
            }
            let info = query_info(&mut handle)?;
            print_info(&info);
            Ok(())
        }
        Command::Solid { r, g, b, seconds } => {
            let (_api, mut handle) = open()?;
            let info = query_info(&mut handle)?;
            println!("strip has {} LEDs, fw {}.{}.{}", info.led_count, info.firmware.0, info.firmware.1, info.firmware.2);
            let t0 = Instant::now();
            let bytes = handle.send_solid([r, g, b], info.led_count)?;
            println!("solid frame: {} bytes in {:?}", bytes, t0.elapsed());
            wait_then_off(&mut handle, info.led_count, seconds)
        }
        Command::Bench {
            frames,
            kind,
            inter_report_delay_us,
        } => {
            let (_api, mut handle) = open()?;
            let info = query_info(&mut handle)?;
            handle.set_inter_report_delay(Duration::from_micros(inter_report_delay_us));
            let n = info.led_count as usize;
            println!(
                "bench: {} LEDs, fw {}.{}.{}, {} frames, {:?}, inter-report delay {} us",
                n,
                info.firmware.0,
                info.firmware.1,
                info.firmware.2,
                frames,
                match kind {
                    FrameKind::PerLed => "per-led records",
                    FrameKind::Merged => "merged ranges",
                },
                inter_report_delay_us
            );
            // Pseudo-random colours so merged runs stay short.
            let mut seed = 0x1234_5678u32;
            let mut colors = vec![[0u8; 3]; n];
            let mut bytes_per_frame = 0;
            let mut durations = Vec::with_capacity(frames as usize);
            let start = Instant::now();
            for f in 0..frames {
                for c in colors.iter_mut() {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    let mut v = (seed >> 16) as u8;
                    if matches!(kind, FrameKind::Merged) {
                        // Smooth frame: colour only changes every few LEDs so ranges merge.
                        v &= 0xe0;
                    }
                    *c = [v, v.rotate_left(3), v.rotate_left(5)];
                }
                let merged = matches!(kind, FrameKind::Merged);
                let t0 = Instant::now();
                bytes_per_frame = handle.send_colors(&colors, merged, info.led_count)?;
                durations.push(t0.elapsed());
                if f == 0 {
                    println!("frame bytes: {bytes_per_frame}, reports: {}", protocol::report_count(bytes_per_frame));
                }
            }
            let total = start.elapsed();
            let fps = frames as f64 / total.as_secs_f64();
            durations.sort();
            let mean = total.as_secs_f64() / frames as f64 * 1000.0;
            let p95 = durations[(durations.len() as f64 * 0.95) as usize];
            let max = *durations.last().unwrap();
            println!(
                "total {:?}  ->  {:.1} fps  | per-frame mean {:.2} ms, p95 {:?}, max {:?}  |  {:.1} KB/s payload",
                total,
                fps,
                mean,
                p95,
                max,
                bytes_per_frame as f64 * fps / 1024.0
            );
            handle.send_solid([0, 0, 0], info.led_count)?;
            Ok(())
        }
        Command::Ranges => {
            let (_api, mut handle) = open()?;
            let info = query_info(&mut handle)?;
            let n = info.led_count;
            if n < 12 {
                bail!("strip reports only {n} LEDs, cannot show the range pattern");
            }
            let mut colors = vec![[0u8, 0, 255]; n as usize];
            for c in colors.iter_mut().take(5) {
                *c = [255, 0, 0];
            }
            for c in colors.iter_mut().skip(5).take(5) {
                *c = [0, 255, 0];
            }
            handle.send_colors(&colors, true, n)?;
            println!("sent merged frame: LEDs 1-5 red, 6-10 green, rest blue");
            wait_then_off(&mut handle, n, 3.0)
        }
        Command::Gradient { seconds } => {
            let (_api, mut handle) = open()?;
            let info = query_info(&mut handle)?;
            let n = info.led_count as usize;
            let colors: Vec<[u8; 3]> = (0..n)
                .map(|i| {
                    let t = i as f32 / (n - 1).max(1) as f32;
                    [(255.0 * (1.0 - t)) as u8, 40, (255.0 * t) as u8]
                })
                .collect();
            handle.send_colors(&colors, false, info.led_count)?;
            println!("sent per-LED gradient over {n} LEDs: LED 1 red -> LED {n} blue");
            wait_then_off(&mut handle, info.led_count, seconds)
        }
        Command::Pacing { frames } => {
            let (_api, mut handle) = open()?;
            let info = query_info(&mut handle)?;
            let n = info.led_count as usize;
            let colors: Vec<[u8; 3]> = (0..n)
                .map(|i| {
                    let v = ((i * 47 + 13) & 0xff) as u8;
                    [v, v.wrapping_mul(3), v.wrapping_mul(7)]
                })
                .collect();
            for delay_us in [0u64, 250, 500, 1000, 2000] {
                handle.set_inter_report_delay(Duration::from_micros(delay_us));
                let start = Instant::now();
                for _ in 0..frames {
                    handle.send_colors(&colors, false, info.led_count)?;
                }
                let elapsed = start.elapsed();
                println!(
                    "inter-report delay {:>4} us: {:.2} ms/frame ({:.1} fps)",
                    delay_us,
                    elapsed.as_secs_f64() * 1000.0 / frames as f64,
                    frames as f64 / elapsed.as_secs_f64()
                );
            }
            handle.send_solid([0, 0, 0], info.led_count)?;
            Ok(())
        }
        Command::Off => {
            let (_api, mut handle) = open()?;
            let info = query_info(&mut handle)?;
            handle.send_solid([0, 0, 0], info.led_count)?;
            println!("strip off");
            Ok(())
        }
    }
}
