use anyhow::{Context, Result, bail};
use base64::Engine as _;
use compact_str::CompactString;
use glance_core::{OcrBox, Rect};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat32bppBGRA,
    IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    STREAM_SEEK_SET,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::WinRT::RoInitialize;
use windows::Win32::System::WinRT::RO_INIT_MULTITHREADED;
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::core::{HSTRING, Interface};

pub struct BgraImage {
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    /// Tightly packed BGRA8 pixels (4 bytes/pixel), top-down.
    pub pixels: Vec<u8>,
}

impl BgraImage {
    /// Computes a 64-bit difference hash (dHash, 9x8 grayscale) for fast unchanged-frame detection.
    pub fn dhash(&self) -> u64 {
        if self.width == 0 || self.height == 0 {
            return 0;
        }
        let mut lum = [[0u32; 9]; 8];
        for gy in 0..8usize {
            let py = ((gy as u64 * self.height as u64) / 8).min(self.height as u64 - 1) as usize;
            for gx in 0..9usize {
                let px = ((gx as u64 * self.width as u64) / 9).min(self.width as u64 - 1) as usize;
                let off = (py * self.width as usize + px) * 4;
                if off + 2 < self.pixels.len() {
                    let b = self.pixels[off] as u32;
                    let g = self.pixels[off + 1] as u32;
                    let r = self.pixels[off + 2] as u32;
                    lum[gy][gx] = (r * 77 + g * 150 + b * 29) >> 8;
                }
            }
        }
        let mut hash = 0u64;
        let mut bit = 0u32;
        for row in &lum {
            for col in 0..8 {
                if row[col] < row[col + 1] {
                    hash |= 1u64 << bit;
                }
                bit += 1;
            }
        }
        hash
    }

    /// Downscales image so longest side <= `max_dim` using fast box/bilinear sampling.
    pub fn downscale_if_needed(self, max_dim: u32) -> Self {
        let longest = self.width.max(self.height);
        if longest <= max_dim || max_dim == 0 {
            return self;
        }
        let scale = max_dim as f64 / longest as f64;
        let nw = ((self.width as f64 * scale).round() as u32).max(1);
        let nh = ((self.height as f64 * scale).round() as u32).max(1);
        let mut out = vec![0u8; (nw * nh * 4) as usize];

        for y in 0..nh {
            let sy = ((y as f64 * self.height as f64) / nh as f64).floor() as u32;
            let sy = sy.min(self.height - 1);
            for x in 0..nw {
                let sx = ((x as f64 * self.width as f64) / nw as f64).floor() as u32;
                let sx = sx.min(self.width - 1);
                let src = ((sy * self.width + sx) * 4) as usize;
                let dst = ((y * nw + x) * 4) as usize;
                out[dst..dst + 4].copy_from_slice(&self.pixels[src..src + 4]);
            }
        }

        Self {
            width: nw,
            height: nh,
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            pixels: out,
        }
    }

    /// Crops a sub-rectangle (in physical desktop coordinates) out of this image in memory.
    pub fn crop(&self, sub: Rect) -> Option<Self> {
        let self_rect = Rect::new(
            self.origin_x,
            self.origin_y,
            self.width as i32,
            self.height as i32,
        );
        let clipped = self_rect.intersection(sub);
        if clipped.is_empty() {
            return None;
        }
        let lx = (clipped.x - self.origin_x) as usize;
        let ly = (clipped.y - self.origin_y) as usize;
        let cw = clipped.w as usize;
        let ch = clipped.h as usize;
        let src_stride = (self.width as usize) * 4;
        let dst_stride = cw * 4;
        let mut pixels = vec![0u8; dst_stride * ch];
        for row in 0..ch {
            let src_off = (ly + row) * src_stride + lx * 4;
            let dst_off = row * dst_stride;
            pixels[dst_off..dst_off + dst_stride]
                .copy_from_slice(&self.pixels[src_off..src_off + dst_stride]);
        }
        Some(Self {
            width: cw as u32,
            height: ch as u32,
            origin_x: clipped.x,
            origin_y: clipped.y,
            pixels,
        })
    }

    /// Draws Set-of-Marks boxes & high-contrast ID labels onto the BGRA buffer in-place.
    pub fn draw_set_of_marks(&mut self, marks: &[(String, Rect)]) {
        for (label, rect) in marks {
            let rx = rect.x - self.origin_x;
            let ry = rect.y - self.origin_y;
            let rw = rect.w;
            let rh = rect.h;
            if rw < 4 || rh < 4 {
                continue;
            }
            // Bright red/orange border (BGRA: B=40, G=90, R=255, A=255)
            self.draw_rect_outline(rx, ry, rw, rh, [40, 90, 255, 255]);
            // Compact dark tag with white label
            let tag_w = (label.len() as i32) * 6 + 4;
            let tag_h = 11;
            self.fill_rect(rx, ry, tag_w, tag_h, [20, 20, 20, 255]);
            self.draw_text_5x7(rx + 2, ry + 2, label, [255, 255, 255, 255]);
        }
    }

    fn set_pixel(&mut self, x: i32, y: i32, bgra: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let idx = ((y as u32 * self.width + x as u32) * 4) as usize;
        if idx + 4 <= self.pixels.len() {
            self.pixels[idx..idx + 4].copy_from_slice(&bgra);
        }
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, bgra: [u8; 4]) {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width as i32);
        let y1 = (y + h).min(self.height as i32);
        for py in y0..y1 {
            for px in x0..x1 {
                self.set_pixel(px, py, bgra);
            }
        }
    }

    fn draw_rect_outline(&mut self, x: i32, y: i32, w: i32, h: i32, bgra: [u8; 4]) {
        for px in x..(x + w) {
            self.set_pixel(px, y, bgra);
            self.set_pixel(px, y + h - 1, bgra);
        }
        for py in y..(y + h) {
            self.set_pixel(x, py, bgra);
            self.set_pixel(x + w - 1, py, bgra);
        }
    }

    fn draw_text_5x7(&mut self, x: i32, y: i32, text: &str, bgra: [u8; 4]) {
        for (ci, ch) in text.chars().enumerate() {
            let glyph = glyph_5x7(ch);
            let gx = x + (ci as i32) * 6;
            for (row, &bits) in glyph.iter().enumerate() {
                for col in 0..5 {
                    if (bits & (1 << (4 - col))) != 0 {
                        self.set_pixel(gx + col, y + row as i32, bgra);
                    }
                }
            }
        }
    }
}

/// Captures a screen region (`rect` in physical desktop pixels) into BGRA8 via GDI BitBlt.
/// Fast (~2-8ms for a window crop) and works reliably across multi-monitor DPI V2, RDP, and VMs.
pub fn capture_screen_region(rect: Rect) -> Result<BgraImage> {
    if rect.is_empty() {
        bail!("Capture region is empty");
    }
    let w = rect.w;
    let h = rect.h;
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            bail!("GetDC(NULL) failed");
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let bmp = CreateCompatibleBitmap(screen_dc, w, h);
        let old = SelectObject(mem_dc, bmp.into());

        let blit_ok = BitBlt(mem_dc, 0, 0, w, h, Some(screen_dc), rect.x, rect.y, SRCCOPY).is_ok();

        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h; // top-down DIB
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB.0;

        let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = if blit_ok {
            GetDIBits(
                mem_dc,
                bmp,
                0,
                h as u32,
                Some(pixels.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };

        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);

        if !blit_ok || lines == 0 {
            bail!("BitBlt / GetDIBits failed for region {:?}", rect);
        }

        // Ensure alpha = 255 (GDI BitBlt leaves alpha undefined/0)
        for chunk in pixels.chunks_exact_mut(4) {
            chunk[3] = 255;
        }

        Ok(BgraImage {
            width: w as u32,
            height: h as u32,
            origin_x: rect.x,
            origin_y: rect.y,
            pixels,
        })
    }
}

/// Captures a specific window using `PrintWindow(PW_RENDERFULLCONTENT)` with fallback to screen BitBlt.
pub fn capture_window_or_region(hwnd: HWND, rect: Rect) -> Result<BgraImage> {
    const PW_RENDERFULLCONTENT: u32 = 2;
    if rect.is_empty() {
        bail!("Window capture rect is empty");
    }
    let w = rect.w;
    let h = rect.h;
    let printed = unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            None
        } else {
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            let bmp = CreateCompatibleBitmap(screen_dc, w, h);
            let old = SelectObject(mem_dc, bmp.into());
            let ok = PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
            let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w;
            bmi.bmiHeader.biHeight = -h;
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB.0;
            let lines = if ok {
                GetDIBits(
                    mem_dc,
                    bmp,
                    0,
                    h as u32,
                    Some(pixels.as_mut_ptr() as *mut _),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            } else {
                0
            };
            SelectObject(mem_dc, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            if ok && lines > 0 && pixels.iter().any(|&b| b != 0) {
                for chunk in pixels.chunks_exact_mut(4) {
                    chunk[3] = 255;
                }
                Some(BgraImage {
                    width: w as u32,
                    height: h as u32,
                    origin_x: rect.x,
                    origin_y: rect.y,
                    pixels,
                })
            } else {
                None
            }
        }
    };
    match printed {
        Some(img) => Ok(img),
        None => capture_screen_region(rect),
    }
}

/// Runs local zero-cost Windows WinRT OCR (`Windows.Media.Ocr`) on an already captured BGRA image,
/// mapping recognized line rectangles back to physical desktop coordinates.
pub fn run_local_ocr_on_image(raw_img: BgraImage) -> Result<Vec<OcrBox>> {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }

    let engine = OcrEngine::TryCreateFromUserProfileLanguages()
        .or_else(|_| {
            let lang = Language::CreateLanguage(&HSTRING::from("en-US"))?;
            OcrEngine::TryCreateFromLanguage(&lang)
        })
        .context("Windows.Media.Ocr engine unavailable (no OCR language pack installed)")?;

    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(2600).min(2048);
    let origin_x = raw_img.origin_x;
    let origin_y = raw_img.origin_y;
    let orig_w = raw_img.width as f64;
    let orig_h = raw_img.height as f64;
    let img = raw_img.downscale_if_needed(max_dim);
    let scale_x = orig_w / img.width.max(1) as f64;
    let scale_y = orig_h / img.height.max(1) as f64;

    let writer = DataWriter::new()?;
    writer.WriteBytes(&img.pixels)?;
    let ibuf = writer.DetachBuffer()?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &ibuf,
        BitmapPixelFormat::Bgra8,
        img.width as i32,
        img.height as i32,
    )?;

    let result = engine.RecognizeAsync(&bitmap)?.join()?;
    let lines = result.Lines()?;
    let mut boxes = Vec::new();

    for line in lines {
        let htext = line.Text()?;
        let line_text = String::from_utf16_lossy(&htext);
        let trimmed = line_text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let words = line.Words()?;
        let mut min_x = f64::MAX;
        let mut min_y = f64::MAX;
        let mut max_x = f64::MIN;
        let mut max_y = f64::MIN;
        for word in words {
            let wr = word.BoundingRect()?;
            min_x = min_x.min(wr.X as f64);
            min_y = min_y.min(wr.Y as f64);
            max_x = max_x.max((wr.X + wr.Width) as f64);
            max_y = max_y.max((wr.Y + wr.Height) as f64);
        }
        if min_x < max_x && min_y < max_y {
            let sx = origin_x + (min_x * scale_x).round() as i32;
            let sy = origin_y + (min_y * scale_y).round() as i32;
            let sw = ((max_x - min_x) * scale_x).round().max(4.0) as i32;
            let sh = ((max_y - min_y) * scale_y).round().max(4.0) as i32;
            boxes.push(OcrBox {
                text: CompactString::new(trimmed),
                rect: Rect::new(sx, sy, sw, sh),
            });
        }
    }

    Ok(boxes)
}

/// Runs local OCR on a screen region (`scope=screen` or `scope=region`).
pub fn run_local_ocr_on_region(rect: Rect) -> Result<Vec<OcrBox>> {
    let img = capture_screen_region(rect)?;
    run_local_ocr_on_image(img)
}

/// Runs local OCR directly on a target window via `PrintWindow(PW_RENDERFULLCONTENT)` (with
/// BitBlt fallback), so even occluded background windows are read cleanly without capturing
/// whatever happens to sit in front of them!
pub fn run_local_ocr_on_window(
    hwnd: HWND,
    window_rect: Rect,
    sub_regions: &[Rect],
) -> Result<Vec<OcrBox>> {
    let full_img = capture_window_or_region(hwnd, window_rect)?;
    if sub_regions.is_empty() {
        return run_local_ocr_on_image(full_img);
    }
    // If a single region covers >= 85% of the window, skip extra crop copy
    if sub_regions.len() == 1 && sub_regions[0].area() * 100 >= window_rect.area() * 85 {
        return run_local_ocr_on_image(full_img);
    }
    let mut all = Vec::new();
    for &r in sub_regions {
        if let Some(cropped) = full_img.crop(r)
            && let Ok(boxes) = run_local_ocr_on_image(cropped)
        {
            all.extend(boxes);
        }
    }
    Ok(all)
}

/// Encodes a `BgraImage` to JPEG using native Windows Imaging Component (WIC) -> base64.
pub fn encode_jpeg_base64(img: &BgraImage) -> Result<String> {
    let bytes = encode_jpeg_bytes(img)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(&bytes))
}

pub fn encode_jpeg_bytes(img: &BgraImage) -> Result<Vec<u8>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .context("CoCreateInstance(CLSID_WICImagingFactory) failed")?;

        let stream = CreateStreamOnHGlobal(Default::default(), true)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;

        let mut frame = None;
        let mut props = None;
        encoder.CreateNewFrame(&mut frame, &mut props)?;
        let frame = frame.context("WIC CreateNewFrame returned None")?;
        frame.Initialize(props.as_ref())?;
        frame.SetSize(img.width, img.height)?;
        let mut fmt = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut fmt)?;
        let stride = img.width * 4;
        frame.WritePixels(img.height, stride, &img.pixels)?;
        frame.Commit()?;
        encoder.Commit()?;

        // Read bytes back from IStream
        let mut pos = 0u64;
        stream.Seek(0, STREAM_SEEK_SET, Some(&mut pos))?;
        let hglobal = windows::Win32::System::Com::StructuredStorage::GetHGlobalFromStream(&stream)?;
        let size = GlobalSize(hglobal);
        if size == 0 {
            bail!("WIC produced empty JPEG stream");
        }
        let ptr = GlobalLock(hglobal) as *const u8;
        if ptr.is_null() {
            bail!("GlobalLock returned null");
        }
        let mut out = vec![0u8; size];
        std::ptr::copy_nonoverlapping(ptr, out.as_mut_ptr(), size);
        let _ = GlobalUnlock(hglobal);
        let _ = std::mem::forget::<Option<InMemoryRandomAccessStream>>(None);
        let _ = Interface::as_raw(&factory);
        Ok(out)
    }
}

/// Tiny built-in 5x7 bitmap font for Set-of-Marks labels (`e0`..`e9`, `o0`..`o9`).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_lowercase() {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        'w' => [0x00, 0x00, 0x11, 0x11, 0x15, 0x15, 0x0A],
        _ => [0x00; 7],
    }
}
