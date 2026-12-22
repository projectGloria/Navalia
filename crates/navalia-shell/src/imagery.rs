//! Bounded Windows image decoding for small UI previews, off the UI thread.
use crate::icons::IconImage;
use std::ffi::c_void;
use windows::Win32::{
    Foundation::RPC_E_CHANGED_MODE,
    Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
        GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapDitherTypeNone,
        WICBitmapEncoderNoCache, WICBitmapInterpolationModeFant,
        WICBitmapInterpolationModeHighQualityCubic, WICBitmapPaletteTypeCustom,
        WICDecodeMetadataCacheOnDemand,
    },
    System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
    },
    UI::Shell::SHCreateMemStream,
};

struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Balanced with successful `CoInitializeEx` on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

fn ensure_com() -> Option<ComGuard> {
    // SAFETY: Uses thread-local STA when COM is not yet initialized so dropping the
    // guard never tears down the process-wide MTA for unrelated concurrent threads.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if hr.is_ok() {
        Some(ComGuard(true))
    } else if hr == RPC_E_CHANGED_MODE {
        Some(ComGuard(false))
    } else {
        None
    }
}

/// Self-initializes COM when needed. Limits are checked before decoding pixels; only a
/// downscaled BGRA buffer is retained. No URI fetching or shell extensions.
#[must_use]
pub fn decode(bytes: &[u8], side: u32, max_pixels: u64) -> Option<IconImage> {
    let _com = ensure_com()?;
    if bytes.is_empty() || bytes.len() > 32 * 1024 * 1024 || !(1..=512).contains(&side) {
        return None;
    }
    // SAFETY: Input bytes and all WIC objects remain alive until CopyPixels
    // completes. The destination is checked and sized for its exact stride.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = SHCreateMemStream(Some(bytes))?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height).ok()?;
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > max_pixels {
            return None;
        }
        let divisor = width.max(height).max(side);
        width = ((u64::from(width) * u64::from(side)) / u64::from(divisor)).max(1) as u32;
        height = ((u64::from(height) * u64::from(side)) / u64::from(divisor)).max(1) as u32;
        let scaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&frame, width, height, WICBitmapInterpolationModeFant)
            .ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        let mut bgra = vec![0; (width * height * 4) as usize];
        converter
            .CopyPixels(std::ptr::null(), width * 4, &mut bgra)
            .ok()?;
        Some(IconImage {
            width,
            height,
            bgra,
        })
    }
}

/// `image` (premultiplied BGRA) enlarged smoothly so its longer side is `side`
/// pixels; `None` when it is not smaller than that.
#[must_use]
pub fn enlarge(image: &IconImage, side: u32) -> Option<IconImage> {
    let longer = image.width.max(image.height);
    let expected = (image.width as usize)
        .checked_mul(image.height as usize)?
        .checked_mul(4)?;
    if image.width == 0
        || image.height == 0
        || longer >= side
        || side > 512
        || image.bgra.len() != expected
    {
        return None;
    }
    let width = (image.width * side / longer).max(1);
    let height = (image.height * side / longer).max(1);
    let _com = ensure_com()?;
    let mut bgra = vec![0; (width * height * 4) as usize];
    // SAFETY: The source and destination have the exact size their strides
    // give, and the WIC objects live until CopyPixels completes.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let source = factory
            .CreateBitmapFromMemory(
                image.width,
                image.height,
                &GUID_WICPixelFormat32bppPBGRA,
                image.width * 4,
                &image.bgra,
            )
            .ok()?;
        let scaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(
                &source,
                width,
                height,
                WICBitmapInterpolationModeHighQualityCubic,
            )
            .ok()?;
        scaler
            .CopyPixels(std::ptr::null(), width * 4, &mut bgra)
            .ok()?;
    }
    Some(IconImage {
        width,
        height,
        bgra,
    })
}

/// Encodes `image` (premultiplied BGRA) as compact baseline JPEG bytes using WIC.
#[must_use]
pub fn encode_jpeg(image: &IconImage) -> Option<Vec<u8>> {
    let _com = ensure_com()?;
    let width = image.width;
    let height = image.height;
    let expected = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(4)?;
    if width == 0 || height == 0 || image.bgra.len() < expected {
        return None;
    }
    let row_bytes = (width as usize).checked_mul(3)?;
    let stride = row_bytes.next_multiple_of(4);
    let mut bgr = vec![0u8; stride.checked_mul(height as usize)?];
    for (row_idx, src_row) in image.bgra[..expected]
        .chunks_exact(width as usize * 4)
        .enumerate()
    {
        let dst_row = &mut bgr[row_idx * stride..row_idx * stride + row_bytes];
        for (src, dst) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
        {
            let alpha = u32::from(src[3]);
            if alpha == 255 {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
            } else {
                dst[0] = (u32::from(src[0]) * 255)
                    .checked_div(alpha)
                    .unwrap_or(0)
                    .min(255) as u8;
                dst[1] = (u32::from(src[1]) * 255)
                    .checked_div(alpha)
                    .unwrap_or(0)
                    .min(255) as u8;
                dst[2] = (u32::from(src[2]) * 255)
                    .checked_div(alpha)
                    .unwrap_or(0)
                    .min(255) as u8;
            }
        }
    }
    // SAFETY: WIC factory, encoder, frame, and memory stream live cleanly through this call.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = SHCreateMemStream(None)?;
        let encoder = factory
            .CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())
            .ok()?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache).ok()?;
        let mut frame = None;
        encoder
            .CreateNewFrame(&mut frame, std::ptr::null_mut())
            .ok()?;
        let frame = frame?;
        frame.Initialize(None).ok()?;
        frame.SetSize(width, height).ok()?;
        let mut format = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut format).ok()?;
        if format != GUID_WICPixelFormat24bppBGR {
            return None;
        }
        frame.WritePixels(height, stride as u32, &bgr).ok()?;
        frame.Commit().ok()?;
        encoder.Commit().ok()?;

        let mut stat = STATSTG::default();
        stream.Stat(&mut stat, STATFLAG_NONAME).ok()?;
        let len = usize::try_from(stat.cbSize).ok()?;
        if len == 0 || len > 16 * 1024 * 1024 {
            return None;
        }
        stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
        let mut out = vec![0u8; len];
        let mut read = 0u32;
        let hr = stream.Read(
            out.as_mut_ptr().cast::<c_void>(),
            len as u32,
            Some(&mut read),
        );
        if hr.is_err() || read as usize == 0 {
            return None;
        }
        out.truncate(read as usize);
        Some(out)
    }
}

/// Read the current monitor's wallpaper once on a blocking worker. Only the
/// small decoded preview leaves this function; its local path is not exposed.
#[must_use]
pub fn wallpaper_preview(window: isize) -> Option<IconImage> {
    use std::{fs::File, io::Read};
    use windows::{
        Win32::{
            Foundation::{HWND, RPC_E_CHANGED_MODE},
            Graphics::Gdi::{
                GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
            },
            System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
            UI::HiDpi::{
                DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                SetThreadDpiAwarenessContext,
            },
            UI::Shell::{DesktopWallpaper, IDesktopWallpaper},
        },
        core::{PCWSTR, PWSTR},
    };
    struct Apartment(bool);
    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: Balances this thread's successful initialization.
                unsafe { CoUninitialize() };
            }
        }
    }
    struct Text(PWSTR);
    struct DpiContext(DPI_AWARENESS_CONTEXT);
    impl Drop for DpiContext {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: Restore this worker thread's previous DPI context.
                unsafe {
                    SetThreadDpiAwarenessContext(self.0);
                }
            }
        }
    }
    impl Drop for Text {
        fn drop(&mut self) {
            // SAFETY: GetWallpaper/GetMonitorDevicePathAt allocate with COM.
            unsafe { CoTaskMemFree(Some(self.0.0.cast())) };
        }
    }
    // SAFETY: Read-only monitor/desktop queries; allocated strings and COM
    // objects are scoped inside the apartment. No shell thumbnail handlers.
    unsafe {
        let initialized = CoInitializeEx(None, COINIT_MULTITHREADED);
        if initialized.is_err() && initialized != RPC_E_CHANGED_MODE {
            return None;
        }
        let _apartment = Apartment(initialized.is_ok());
        // DesktopWallpaper always returns physical rectangles; GetMonitorInfo
        // otherwise virtualizes them on pool/test threads at e.g. 125% DPI.
        let _dpi = DpiContext(SetThreadDpiAwarenessContext(
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        ));
        let desktop: IDesktopWallpaper = CoCreateInstance(
            &DesktopWallpaper,
            None,
            windows::Win32::System::Com::CLSCTX_ALL,
        )
        .ok()?;
        let monitor = MonitorFromWindow(HWND(window as *mut _), MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let mut path = None;
        for index in 0..desktop.GetMonitorDevicePathCount().ok()?.min(64) {
            let id = Text(desktop.GetMonitorDevicePathAt(index).ok()?);
            if id.0.is_null() {
                continue;
            }
            if desktop.GetMonitorRECT(PCWSTR(id.0.0)).ok()? == info.rcMonitor {
                let wallpaper = Text(desktop.GetWallpaper(PCWSTR(id.0.0)).ok()?);
                if !wallpaper.0.is_null() {
                    path = wallpaper.0.to_string().ok();
                }
                break;
            }
        }
        let path = path.filter(|path| !path.is_empty() && !path.starts_with(r"\\"))?;
        let file = File::open(path).ok()?;
        if file.metadata().ok()?.len() > 32 * 1024 * 1024 {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(32 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        decode(&bytes, 384, 40_000_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_decoder_limits_images_and_rejects_corrupt_inputs() -> windows::core::Result<()> {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
        // SAFETY: This test owns and balances this thread's COM initialization.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        let bytes = include_bytes!("../../../assets/media-fallback.png");
        let image = decode(bytes, 32, 1_000_000);
        let too_many_pixels = decode(bytes, 32, 1);
        let corrupt = decode(b"not an encoded image", 32, 1_000_000);
        unsafe {
            CoUninitialize();
        }
        let image = image.ok_or_else(|| {
            windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL)
        })?;
        assert!(image.width <= 32 && image.height <= 32);
        assert_eq!(image.bgra.len(), (image.width * image.height * 4) as usize);
        assert!(too_many_pixels.is_none() && corrupt.is_none());
        assert!(decode(bytes, 0, 1_000_000).is_none());
        assert!(decode(bytes, 513, 1_000_000).is_none());
        let encoded = encode_jpeg(&image).ok_or_else(|| {
            windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL)
        })?;
        assert!(encoded.starts_with(&[0xFF, 0xD8]));
        let decoded_back = decode(&encoded, 32, 1_000_000);
        assert!(decoded_back.is_some());
        Ok(())
    }

    #[test]
    #[ignore = "Read-only probe of the connected Windows desktop wallpaper"]
    fn native_wallpaper_preview_is_bounded() {
        let started = std::time::Instant::now();
        let desktop = unsafe { windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow() };
        if let Some(image) = wallpaper_preview(desktop.0 as isize) {
            assert!(image.width <= 384 && image.height <= 384);
            assert_eq!(image.bgra.len(), (image.width * image.height * 4) as usize);
            eprintln!(
                "wallpaper preview: {}x{}, {:?}",
                image.width,
                image.height,
                started.elapsed()
            );
        } else {
            eprintln!(
                "No readable image wallpaper (a supported fallback), {:?}",
                started.elapsed()
            );
        }
    }
}
