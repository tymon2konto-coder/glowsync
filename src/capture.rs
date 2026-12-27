//! Windows screen capture: DXGI Desktop Duplication with a GPU downscale pass.
//!
//! The desktop texture (8-bit BGRA, 10-bit RGB, or 16-bit float scRGB for
//! HDR) is drawn to a small RGBA16F render target with a fullscreen triangle
//! shader that converts the pixels to **linear sRGB float**. Only that small
//! texture (320 x 180 by default, about 460 KB) is copied back to the CPU, so
//! the CPU never touches a full-resolution frame.
//!
//! HDR handling (`capture.hdr = "auto"`):
//! * `R16G16B16A16_FLOAT` (scRGB): linear, divided by the desktop SDR white
//!   level in scRGB units (nits / 80) so SDR white becomes 1.0.
//! * `R10G10B10A2` with an HDR10 (PQ / Rec.2020) colour space: ST.2084 EOTF,
//!   Rec.2020 -> Rec.709 matrix, divided by the SDR white level in nits.
//! * everything else: treated as sRGB-encoded and linearised.

#![allow(unsafe_op_in_unsafe_fn)]

use std::ffi::{CString, c_void};

use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCSTR};

use windows::Win32::System::Performance::QueryPerformanceCounter;

use crate::config::HdrMode;
use crate::pipeline::LinearFrame;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub index: u32,
    /// Top-left of the monitor in Windows desktop pixels.
    pub x: i32,
    pub y: i32,
    pub name: String,
    pub adapter: String,
    pub width: u32,
    pub height: u32,
    pub rotation_deg: u32,
    pub hdr: bool,
}

impl MonitorInfo {
    pub fn label(&self) -> String {
        format!(
            "#{} {}x{}{} ({})",
            self.index,
            self.width,
            self.height,
            if self.hdr { " HDR" } else { "" },
            self.name
        )
    }
}

#[derive(Debug)]
pub enum CaptureError {
    /// No new frame within the timeout (normal when the screen is static).
    Timeout,
    /// Desktop duplication was lost (mode change, lock screen, GPU reset).
    AccessLost,
    Other(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureError::Timeout => write!(f, "no new frame"),
            CaptureError::AccessLost => write!(f, "desktop duplication lost"),
            CaptureError::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for CaptureError {}

impl From<windows::core::Error> for CaptureError {
    fn from(e: windows::core::Error) -> Self {
        CaptureError::Other(format!("{} (0x{:08x})", e.message(), e.code().0))
    }
}

fn wide_to_string(w: &[u16]) -> String {
    let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..len])
}

/// List attached outputs in DXGI order (the same order `capture.monitor` uses).
pub fn monitors() -> Vec<MonitorInfo> {
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut index = 0u32;
        for ai in 0..16u32 {
            let Ok(adapter) = factory.EnumAdapters1(ai) else {
                break;
            };
            let adapter_name = adapter.GetDesc1().map(|d| wide_to_string(&d.Description)).unwrap_or_default();
            for oi in 0..16u32 {
                let Ok(output) = adapter.EnumOutputs(oi) else {
                    break;
                };
                let Ok(desc) = output.GetDesc() else {
                    continue;
                };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let w = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(0) as u32;
                let h = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(0) as u32;
                let mut hdr = false;
                if let Ok(output6) = output.cast::<IDXGIOutput6>() {
                    if let Ok(d1) = output6.GetDesc1() {
                        hdr = d1.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                            && d1.ColorSpace != DXGI_COLOR_SPACE_RGB_STUDIO_G22_NONE_P709;
                    }
                }
                let rotation_deg = match desc.Rotation {
                    DXGI_MODE_ROTATION_ROTATE90 => 90,
                    DXGI_MODE_ROTATION_ROTATE180 => 180,
                    DXGI_MODE_ROTATION_ROTATE270 => 270,
                    _ => 0,
                };
                out.push(MonitorInfo {
                    index,
                    x: desc.DesktopCoordinates.left,
                    y: desc.DesktopCoordinates.top,
                    name: wide_to_string(&desc.DeviceName),
                    adapter: adapter_name.clone(),
                    width: w,
                    height: h,
                    rotation_deg,
                    hdr,
                });
                index += 1;
            }
        }
        out
    }
}

/// SDR white level in nits for the display with GDI name `gdi_device`
/// (e.g. `\\.\DISPLAY1`), from the Windows display configuration.
fn sdr_white_nits(gdi_device: &[u16]) -> Option<f32> {
    unsafe {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count).ok().ok()?;
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
        .ok()
        .ok()?;
        let want = wide_to_string(gdi_device);
        for path in paths.iter().take(path_count as usize) {
            // Source (the GDI display name) and target (the monitor) are linked.
            let source = &path.sourceInfo;
            let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            src_name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src_name.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src_name.header.adapterId = source.adapterId;
            src_name.header.id = source.id;
            if DisplayConfigGetDeviceInfo(&mut src_name.header) != 0 {
                continue;
            }
            let view = wide_to_string(&src_name.viewGdiDeviceName);
            if !want.is_empty() && view != want {
                continue;
            }
            let target = &path.targetInfo;
            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
            white.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
            white.header.size = std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
            white.header.adapterId = target.adapterId;
            white.header.id = target.id;
            if DisplayConfigGetDeviceInfo(&mut white.header) == 0 && white.SDRWhiteLevel > 0 {
                // Value is in units of 1/1000 of 80 nits.
                return Some(white.SDRWhiteLevel as f32 / 1000.0 * 80.0);
            }
        }
        None
    }
}

const HLSL: &str = r#"
Texture2D<float4> srcTex : register(t0);
SamplerState linearSampler : register(s0);

struct VSOut {
    float4 pos : SV_POSITION;
    float2 uv : TEXCOORD0;
};

VSOut VSMain(uint id : SV_VertexID) {
    VSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.uv = uv;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    return o;
}

float3 srgb_to_linear(float3 c) {
    return lerp(c / 12.92, pow((abs(c) + 0.055) / 1.055, 2.4), step(0.04045, c));
}

// Box average over one output pixel's full source footprint: 16 bilinear
// taps (4 x 4) spread across the footprint (uv step = ddx + ddy of the
// interpolated uv), so every source pixel inside the footprint contributes.
// EXPR converts one raw tap to linear light; the average is in linear light.
#define BOX_AVERAGE(EXPR) \
    float2 fp = abs(ddx(uv)) + abs(ddy(uv)); \
    float3 acc = float3(0.0, 0.0, 0.0); \
    for (int ty = 0; ty < 4; ty++) { \
        for (int tx = 0; tx < 4; tx++) { \
            float2 o = (float2(tx, ty) + 0.5) * 0.25 - 0.5; \
            float3 s = srcTex.SampleLevel(linearSampler, uv + o * fp, 0).rgb; \
            acc += EXPR; \
        } \
    } \
    return acc * (1.0 / 16.0);

float3 srgb_box(float2 uv) {
    BOX_AVERAGE(srgb_to_linear(saturate(s)))
}

float4 PSSrgb(VSOut i) : SV_Target {
    return float4(srgb_box(i.uv), 1.0);
}

float3 scrgb_box(float2 uv) {
    BOX_AVERAGE(max(s / SDR_SCALE, 0.0))
}

float4 PSScrgb(VSOut i) : SV_Target {
    return float4(scrgb_box(i.uv), 1.0);
}

float3 pq_to_linear(float3 v) {
    float m1 = 2610.0 / 16384.0;
    float m2 = 2523.0 / 32.0;
    float c1 = 3424.0 / 4096.0;
    float c2 = 2413.0 / 128.0;
    float c3 = 2392.0 / 128.0;
    float3 p = pow(max(v, 0.0), 1.0 / m2);
    return pow(max(p - c1, 0.0) / max(c2 - c3 * p, 1e-6), 1.0 / m1);
}

float3 hdr10_box(float2 uv) {
    BOX_AVERAGE(pq_to_linear(saturate(s)) * 10000.0)
}

float4 PSHdr10(VSOut i) : SV_Target {
    float3 nits = hdr10_box(i.uv);
    float3 c = float3(
        dot(nits, float3(1.6605, -0.5876, -0.0728)),
        dot(nits, float3(-0.1246, 1.1329, -0.0083)),
        dot(nits, float3(-0.0182, -0.1006, 1.1187)));
    return float4(max(c / SDR_SCALE, 0.0), 1.0);
}
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShaderKind {
    Srgb,
    Scrgb,
    Hdr10,
}

unsafe fn compile_shader(src: &str, entry: &str, target: &str) -> Result<Vec<u8>, CaptureError> {
    let entry_c = CString::new(entry).unwrap();
    let target_c = CString::new(target).unwrap();
    let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
    let mut errors: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
    let result = unsafe {
        D3DCompile(
            src.as_ptr() as *const c_void,
            src.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry_c.as_ptr() as *const u8),
            PCSTR(target_c.as_ptr() as *const u8),
            0,
            0,
            &mut blob,
            Some(&mut errors),
        )
    };
    if let Err(e) = result {
        let msg = match &errors {
            Some(b) => unsafe {
                let ptr = b.GetBufferPointer() as *const u8;
                let len = b.GetBufferSize();
                String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned()
            },
            None => String::new(),
        };
        return Err(CaptureError::Other(format!("shader compile ({entry}) failed: {e} {msg}")));
    }
    let blob = blob.ok_or_else(|| CaptureError::Other("shader compile returned no bytecode".into()))?;
    let bytes = unsafe {
        let ptr = blob.GetBufferPointer() as *const u8;
        let len = blob.GetBufferSize();
        std::slice::from_raw_parts(ptr, len).to_vec()
    };
    Ok(bytes)
}

/// Desktop Duplication capturer for one monitor.
pub struct DxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    color_space: DXGI_COLOR_SPACE_TYPE,
    hdr_mode: HdrMode,
    small_width: u32,
    vs: ID3D11VertexShader,
    ps_srgb: ID3D11PixelShader,
    ps_scrgb: ID3D11PixelShader,
    ps_hdr10: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    rt: Option<ID3D11Texture2D>,
    rtv: Option<ID3D11RenderTargetView>,
    staging: Option<ID3D11Texture2D>,
    rt_w: u32,
    rt_h: u32,
    pub source_w: u32,
    pub source_h: u32,
    pub sdr_white_nits: f32,
    /// `LastPresentTime` of the last acquired frame (100 ns QPC ticks).
    pub last_present_time: i64,
    /// QPC reading taken right after the last frame was acquired.
    pub last_acquire_qpc: i64,
}

impl DxgiCapturer {
    pub fn new(monitor_index: u32, small_width: u32, hdr_mode: HdrMode) -> Result<Self, CaptureError> {
        unsafe { Self::new_inner(monitor_index, small_width, hdr_mode) }
    }

    unsafe fn new_inner(monitor_index: u32, small_width: u32, hdr_mode: HdrMode) -> Result<Self, CaptureError> {
        // Create the default hardware device, then take its own DXGI adapter.
        // (Passing an adapter from EnumAdapters1 straight into D3D11CreateDevice
        // fails with E_INVALIDARG on this setup; the default adapter is the same GPU.)
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| CaptureError::Other(format!("D3D11CreateDevice: {}", e.message())))?;
        }
        let device = device.ok_or_else(|| CaptureError::Other("D3D11 device creation returned nothing".into()))?;
        let context = context.ok_or_else(|| CaptureError::Other("D3D11 context creation returned nothing".into()))?;
        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| CaptureError::Other(format!("IDXGIDevice cast: {}", e.message())))?;
        let adapter: IDXGIAdapter = dxgi_device
            .GetAdapter()
            .map_err(|e| CaptureError::Other(format!("GetAdapter: {}", e.message())))?;

        // Pick the requested attached output of that adapter.
        let mut chosen: Option<(IDXGIOutput, DXGI_OUTPUT_DESC)> = None;
        let mut index = 0u32;
        for oi in 0..16u32 {
            let Ok(output) = (unsafe { adapter.EnumOutputs(oi) }) else {
                break;
            };
            let Ok(desc) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            if index == monitor_index {
                chosen = Some((output, desc));
                break;
            }
            index += 1;
        }
        let (output, desc) = chosen.ok_or_else(|| {
            CaptureError::Other(format!(
                "monitor #{monitor_index} not found on the default GPU ({} attached output(s) available)",
                index
            ))
        })?;

        let output1: IDXGIOutput1 = output
            .cast()
            .map_err(|e| CaptureError::Other(format!("IDXGIOutput1 cast: {}", e.message())))?;
        let duplication = output1
            .DuplicateOutput(&device)
            .map_err(|e| CaptureError::Other(format!("DuplicateOutput: {}", e.message())))?;
        let (color_space, gdi_name) = match output.cast::<IDXGIOutput6>().and_then(|o| o.GetDesc1()) {
            Ok(d1) => (d1.ColorSpace, desc.DeviceName),
            Err(_) => (DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, desc.DeviceName),
        };
        let sdr_white_nits = sdr_white_nits(&gdi_name).unwrap_or(200.0);

        let scrgb_src = HLSL.replace("SDR_SCALE", &format!("{:.6}", (sdr_white_nits / 80.0).max(1e-3)));
        let hdr10_src = HLSL.replace("SDR_SCALE", &format!("{:.6}", sdr_white_nits.max(1.0)));

        let plain_src = HLSL.replace("SDR_SCALE", "1.0");
        let vs_code = unsafe { compile_shader(&plain_src, "VSMain", "vs_5_0")? };
        let ps_srgb_code = unsafe { compile_shader(&plain_src, "PSSrgb", "ps_5_0")? };
        let ps_scrgb_code = unsafe { compile_shader(&scrgb_src, "PSScrgb", "ps_5_0")? };
        let ps_hdr10_code = unsafe { compile_shader(&hdr10_src, "PSHdr10", "ps_5_0")? };

        let mut vs = None;
        let mut ps_srgb = None;
        let mut ps_scrgb = None;
        let mut ps_hdr10 = None;
        unsafe {
            device
                .CreateVertexShader(&vs_code, None, Some(&mut vs))
                .map_err(|e| CaptureError::Other(format!("CreateVertexShader: {}", e.message())))?;
            device
                .CreatePixelShader(&ps_srgb_code, None, Some(&mut ps_srgb))
                .map_err(|e| CaptureError::Other(format!("CreatePixelShader(srgb): {}", e.message())))?;
            device
                .CreatePixelShader(&ps_scrgb_code, None, Some(&mut ps_scrgb))
                .map_err(|e| CaptureError::Other(format!("CreatePixelShader(scrgb): {}", e.message())))?;
            device
                .CreatePixelShader(&ps_hdr10_code, None, Some(&mut ps_hdr10))
                .map_err(|e| CaptureError::Other(format!("CreatePixelShader(hdr10): {}", e.message())))?;
        }

        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_ALWAYS,
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler = None;
        unsafe { device.CreateSamplerState(&sampler_desc, Some(&mut sampler)) }
            .map_err(|e| CaptureError::Other(format!("CreateSamplerState: {}", e.message())))?;

        let source_w = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(1) as u32;
        let source_h = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(1) as u32;

        let mut this = Self {
            device,
            context,
            duplication,
            color_space,
            hdr_mode,
            small_width: small_width.max(16),
            vs: vs.take().unwrap(),
            ps_srgb: ps_srgb.take().unwrap(),
            ps_scrgb: ps_scrgb.take().unwrap(),
            ps_hdr10: ps_hdr10.take().unwrap(),
            sampler: sampler.take().unwrap(),
            rt: None,
            rtv: None,
            staging: None,
            rt_w: 0,
            rt_h: 0,
            source_w,
            source_h,
            sdr_white_nits,
            last_present_time: 0,
            last_acquire_qpc: 0,
        };
        let (tw, th) = this.target_size(source_w, source_h);
        unsafe { this.ensure_target(tw, th)? };
        Ok(this)
    }

    fn target_size(&self, src_w: u32, src_h: u32) -> (u32, u32) {
        if src_w <= self.small_width {
            (src_w, src_h)
        } else {
            let w = self.small_width;
            let h = ((src_h as f64) * (w as f64) / (src_w as f64)).round().max(1.0) as u32;
            (w, h)
        }
    }

    /// (Re)create the small RGBA16F render target, its view and the staging copy.
    unsafe fn ensure_target(&mut self, w: u32, h: u32) -> Result<(), CaptureError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut rt = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut rt)) }
            .map_err(|e| CaptureError::Other(format!("CreateTexture2D(rt {}x{}): {}", w, h, e.message())))?;
        let rt = rt.ok_or_else(|| CaptureError::Other("render target creation failed".into()))?;
        let mut rtv = None;
        unsafe { self.device.CreateRenderTargetView(&rt, None, Some(&mut rtv)) }
            .map_err(|e| CaptureError::Other(format!("CreateRenderTargetView: {}", e.message())))?;
        let rtv = rtv.ok_or_else(|| CaptureError::Other("render target view creation failed".into()))?;

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc
        };
        let mut staging = None;
        unsafe { self.device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
            .map_err(|e| CaptureError::Other(format!("CreateTexture2D(staging): {}", e.message())))?;
        let staging = staging.ok_or_else(|| CaptureError::Other("staging texture creation failed".into()))?;
        self.rt = Some(rt);
        self.rtv = Some(rtv);
        self.staging = Some(staging);
        self.rt_w = w;
        self.rt_h = h;
        Ok(())
    }

    fn shader_kind(&self, format: DXGI_FORMAT) -> ShaderKind {
        if self.hdr_mode == HdrMode::Off {
            return ShaderKind::Srgb;
        }
        match format {
            DXGI_FORMAT_R16G16B16A16_FLOAT => ShaderKind::Scrgb,
            DXGI_FORMAT_R10G10B10A2_UNORM if self.color_space == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 => {
                ShaderKind::Hdr10
            }
            _ => ShaderKind::Srgb,
        }
    }

    /// Wait for the next desktop frame, downscale it on the GPU and convert
    /// it to linear RGBA f32 in `out`. `out` is resized to the small frame.
    pub fn acquire(&mut self, out: &mut LinearFrame) -> Result<(), CaptureError> {
        unsafe { self.acquire_inner(out) }
    }

    unsafe fn acquire_inner(&mut self, out: &mut LinearFrame) -> Result<(), CaptureError> {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let acquired = unsafe {
            self.duplication
                .AcquireNextFrame(16, &mut frame_info, &mut resource)
        };
        if let Err(e) = acquired {
            let code = e.code();
            if code == DXGI_ERROR_WAIT_TIMEOUT {
                return Err(CaptureError::Timeout);
            }
            if code == DXGI_ERROR_ACCESS_LOST {
                return Err(CaptureError::AccessLost);
            }
            return Err(CaptureError::Other(format!(
                "AcquireNextFrame failed: {} (0x{:08x})",
                e.message(),
                code.0
            )));
        }
        // From here on every exit path must call ReleaseFrame.
        let result = unsafe { self.process_acquired(resource, out) };
        let mut qpc = 0i64;
        unsafe {
            let _ = QueryPerformanceCounter(&mut qpc);
        }
        self.last_present_time = frame_info.LastPresentTime;
        self.last_acquire_qpc = qpc;
        let _ = unsafe { self.duplication.ReleaseFrame() };
        result
    }

    unsafe fn process_acquired(&mut self, resource: Option<IDXGIResource>, out: &mut LinearFrame) -> Result<(), CaptureError> {
        let resource = resource.ok_or_else(|| CaptureError::Other("AcquireNextFrame returned no resource".into()))?;
        let texture: ID3D11Texture2D = resource.cast()?;
        let mut tdesc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut tdesc) };
        let (tw, th) = self.target_size(tdesc.Width, tdesc.Height);
        if tw != self.rt_w || th != self.rt_h {
            unsafe { self.ensure_target(tw, th)? };
        }
        self.source_w = tdesc.Width;
        self.source_h = tdesc.Height;
        let kind = self.shader_kind(tdesc.Format);

        let mut srv: Option<ID3D11ShaderResourceView> = None;
        unsafe { self.device.CreateShaderResourceView(&texture, None, Some(&mut srv))? };
        let srv = srv.ok_or_else(|| CaptureError::Other("frame SRV creation failed".into()))?;
        let ps = match kind {
            ShaderKind::Srgb => &self.ps_srgb,
            ShaderKind::Scrgb => &self.ps_scrgb,
            ShaderKind::Hdr10 => &self.ps_hdr10,
        };
        let rtv = self.rtv.as_ref().ok_or_else(|| CaptureError::Other("no render target".into()))?;
        let rt = self.rt.as_ref().ok_or_else(|| CaptureError::Other("no render target".into()))?;
        let staging = self.staging.as_ref().ok_or_else(|| CaptureError::Other("no staging texture".into()))?;
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: tw as f32,
            Height: th as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        unsafe {
            let ctx = &self.context;
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None::<&ID3D11DepthStencilView>);
            ctx.RSSetViewports(Some(&[viewport]));
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(ps, None);
            ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.Draw(3, 0);
            ctx.CopyResource(staging, rt);
            // Unbind the desktop texture before the frame is released.
            let none: [Option<ID3D11ShaderResourceView>; 1] = [None];
            ctx.PSSetShaderResources(0, Some(&none));
        }
        drop(srv);

        // Read the small RGBA16F texture back to the CPU.
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        let w = tw as usize;
        let h = th as usize;
        if out.width != w || out.height != h || out.data.len() != w * h * 4 {
            *out = LinearFrame::new(w, h);
        }
        let row_pitch = mapped.RowPitch as usize;
        for y in 0..h {
            let row = unsafe { std::slice::from_raw_parts((mapped.pData as *const u8).add(y * row_pitch) as *const u16, w * 4) };
            let dst = &mut out.data[y * w * 4..(y + 1) * w * 4];
            for (d, &s) in dst.iter_mut().zip(row.iter()) {
                *d = half_to_f32(s);
            }
        }
        unsafe { self.context.Unmap(staging, 0) };
        Ok(())
    }
}

/// IEEE 754 binary16 -> binary32.
#[inline]
pub fn half_to_f32(h: u16) -> f32 {
    let sign = ((h >> 15) as u32) << 31;
    let exp = ((h >> 10) & 0x1f) as u32;
    let mant = (h & 0x3ff) as u32;
    let bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Subnormal half: value = mant * 2^-24.
            let v = mant as f32 * (1.0 / 16_777_216.0);
            return if sign != 0 { -v } else { v };
        }
    } else if exp == 31 {
        sign | (0xff << 23) | (mant << 13)
    } else {
        sign | ((exp + 127 - 15) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_conversion_matches_known_values() {
        assert_eq!(half_to_f32(0x0000), 0.0);
        assert_eq!(half_to_f32(0x8000), -0.0);
        assert_eq!(half_to_f32(0x3c00), 1.0);
        assert_eq!(half_to_f32(0x4000), 2.0);
        assert_eq!(half_to_f32(0x3800), 0.5);
        assert_eq!(half_to_f32(0xbc00), -1.0);
        assert_eq!(half_to_f32(0x0001), 1.0 / 16_777_216.0);
        assert!((half_to_f32(0x3555) - 0.33325195).abs() < 1e-6);
        assert!(half_to_f32(0x7c00).is_infinite());
        assert!(half_to_f32(0x7e00).is_nan());
    }

    #[test]
    fn box_filter_shaders_compile() {
        let plain = HLSL.replace("SDR_SCALE", "1.0");
        for (entry, target) in [("VSMain", "vs_5_0"), ("PSSrgb", "ps_5_0"), ("PSScrgb", "ps_5_0"), ("PSHdr10", "ps_5_0")] {
            let r = unsafe { compile_shader(&plain, entry, target) };
            assert!(r.is_ok(), "{entry}: {:?}", r.err());
        }
    }

    #[test]
    fn monitors_enumerate_without_error() {
        // Must not panic on any machine; the list may be empty on a headless box.
        let m = monitors();
        for (i, info) in m.iter().enumerate() {
            assert_eq!(info.index, i as u32);
            assert!(info.width > 0 && info.height > 0);
        }
        println!("monitors: {m:?}");
    }
}
