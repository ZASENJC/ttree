//! 图像预处理：解码 PNG 并以截图边缘自适应背景色填充边距，生成 8-bit sRGB `CGImage`。
//!
//! 关键改进：
//! 旧版在 <128px 的小截图四周填充纯白 `(1.0, 1.0, 1.0)`，导致深色模式（白字黑底）单行截图
//! 产生刺眼的白框伪影，干扰 Vision 行检测。新版自动采样原图四周边缘像素的平均色进行无缝填充。

#![cfg(target_os = "macos")]

use std::ffi::c_void;

use objc2_core_foundation::{CFData, CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    kCGColorSpaceSRGB, CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext,
    CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_image_io::CGImageSource;

const MIN_DIMENSION: usize = 128;
const BORDER: usize = 16;
const MAX_PIXELS: usize = 32_000_000;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFStringCreateWithBytes(
        alloc: *const c_void,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_representation: bool,
    ) -> *const c_void;
    fn CFDictionaryCreate(
        alloc: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFAttributedStringCreate(
        alloc: *const c_void,
        str: *const c_void,
        attributes: *const c_void,
    ) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

#[link(name = "CoreText", kind = "framework")]
extern "C" {
    static kCTFontAttributeName: *const c_void;
    fn CTFontCreateUIFontForLanguage(
        ui_type: u32,
        size: f64,
        language: *const c_void,
    ) -> *const c_void;
    fn CTLineCreateWithAttributedString(attr_string: *const c_void) -> *const c_void;
    fn CTLineDraw(line: *const c_void, context: *const c_void);
}

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CT_FONT_UI_FONT_SYSTEM: u32 = 2;

pub fn prepare_png(bytes: &[u8]) -> Result<CFRetained<CGImage>, String> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || bytes.len() < 24 {
        return Err("截图不是有效的 PNG 图片，请重新框选。".to_string());
    }
    if &bytes[12..16] != b"IHDR" {
        return Err("截图 PNG 缺少图片尺寸信息，请重新框选。".to_string());
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap()) as usize;
    let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap()) as usize;
    canvas_size(width, height)?;

    let data = CFData::from_bytes(bytes);
    let source = unsafe { CGImageSource::with_data(&data, None) }
        .ok_or_else(|| "系统无法读取截图 PNG，请重新框选。".to_string())?;
    let image = unsafe { source.image_at_index(0, None) }
        .ok_or_else(|| "截图 PNG 解码失败，请重新框选。".to_string())?;
    let width = CGImage::width(Some(&image));
    let height = CGImage::height(Some(&image));
    let (canvas_width, canvas_height) = canvas_size(width, height)?;

    prepare_cg_image(&image, width, height, canvas_width, canvas_height)
}

/// 单次分配 + 单次绘制：直接将原图绘制到目标画布居中区域，读取其外圈 1px 计算自适应背景色，
/// 再仅填充上下左右 4 条边距区域，避免旧版对整张 Retina 大图重复分配与二次绘制。
fn prepare_cg_image(
    image: &CGImage,
    width: usize,
    height: usize,
    canvas_width: usize,
    canvas_height: usize,
) -> Result<CFRetained<CGImage>, String> {
    let color_space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
        .ok_or_else(|| "创建 OCR 色彩空间失败".to_string())?;
    let bitmap_info = CGImageAlphaInfo::NoneSkipLast.0 | CGImageByteOrderInfo::Order32Big.0;

    let offset_x = (canvas_width - width) / 2;
    let offset_y = (canvas_height - height) / 2;
    // CGBitmapContext 内存行 0 对应 CG 坐标顶部（y = canvas_height - 1）
    let top_pad = canvas_height - height - offset_y;

    let mut buf = vec![255u8; canvas_width * canvas_height * 4];
    let context = unsafe {
        CGBitmapContextCreate(
            buf.as_mut_ptr().cast(),
            canvas_width,
            canvas_height,
            8,
            canvas_width * 4,
            Some(&color_space),
            bitmap_info,
        )
    }
    .ok_or_else(|| "创建 OCR 位图失败".to_string())?;

    CGContext::draw_image(
        Some(&context),
        rect(offset_x, offset_y, width, height),
        Some(image),
    );

    let (bg_r, bg_g, bg_b) =
        sample_region_border_rgb(&buf, canvas_width, offset_x, top_pad, width, height);

    fill_padding_strips(
        &mut buf,
        canvas_width,
        canvas_height,
        offset_x,
        top_pad,
        width,
        height,
        [bg_r, bg_g, bg_b, 255],
    );

    CGBitmapContextCreateImage(Some(&context)).ok_or_else(|| "生成 OCR 位图失败".to_string())
}

/// 从已绘制到画布缓冲区的子区域 `(origin_x..origin_x+width, origin_y..origin_y+height)` 采样外圈 1px 平均 RGB。
fn sample_region_border_rgb(
    buf: &[u8],
    stride_px: usize,
    origin_x: usize,
    origin_y: usize,
    width: usize,
    height: usize,
) -> (u8, u8, u8) {
    let mut r_sum: u64 = 0;
    let mut g_sum: u64 = 0;
    let mut b_sum: u64 = 0;
    let mut count: u64 = 0;

    let mut add_pixel = |x: usize, y: usize| {
        let idx = (y * stride_px + x) * 4;
        r_sum += buf[idx] as u64;
        g_sum += buf[idx + 1] as u64;
        b_sum += buf[idx + 2] as u64;
        count += 1;
    };

    let y_top = origin_y;
    let y_bottom = origin_y + height - 1;
    for x in origin_x..(origin_x + width) {
        add_pixel(x, y_top);
        if height > 1 {
            add_pixel(x, y_bottom);
        }
    }
    if height > 2 {
        let x_left = origin_x;
        let x_right = origin_x + width - 1;
        for y in (origin_y + 1)..y_bottom {
            add_pixel(x_left, y);
            if width > 1 {
                add_pixel(x_right, y);
            }
        }
    }

    if count == 0 {
        return (255, 255, 255);
    }
    (
        ((r_sum + count / 2) / count) as u8,
        ((g_sum + count / 2) / count) as u8,
        ((b_sum + count / 2) / count) as u8,
    )
}

#[allow(clippy::too_many_arguments)]
fn fill_padding_strips(
    buf: &mut [u8],
    canvas_width: usize,
    canvas_height: usize,
    origin_x: usize,
    origin_y: usize,
    width: usize,
    height: usize,
    rgba: [u8; 4],
) {
    let fill_row_range = |buf: &mut [u8], y: usize, x_start: usize, x_end: usize| {
        let row_start = (y * canvas_width + x_start) * 4;
        let row_end = (y * canvas_width + x_end) * 4;
        for px in buf[row_start..row_end].chunks_exact_mut(4) {
            px.copy_from_slice(&rgba);
        }
    };

    for y in 0..origin_y {
        fill_row_range(buf, y, 0, canvas_width);
    }
    for y in (origin_y + height)..canvas_height {
        fill_row_range(buf, y, 0, canvas_width);
    }
    let right_x = origin_x + width;
    for y in origin_y..(origin_y + height) {
        if origin_x > 0 {
            fill_row_range(buf, y, 0, origin_x);
        }
        if right_x < canvas_width {
            fill_row_range(buf, y, right_x, canvas_width);
        }
    }
}

/// 合成一张包含独立纯英文行与纯中文行的微型 sRGB `CGImage`，
/// 用于单次预热同时触发 Apple Vision 文本检测器、拉丁识别器与 CJK 识别器的模型/E5RT 缓存编译。
pub fn render_warmup_image() -> Result<CFRetained<CGImage>, String> {
    const WIDTH: usize = 240;
    const HEIGHT: usize = 104;

    let color_space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
        .ok_or_else(|| "创建预热图像色彩空间失败".to_string())?;
    let bitmap_info = CGImageAlphaInfo::NoneSkipLast.0 | CGImageByteOrderInfo::Order32Big.0;

    let context = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            WIDTH,
            HEIGHT,
            8,
            WIDTH * 4,
            Some(&color_space),
            bitmap_info,
        )
    }
    .ok_or_else(|| "创建预热图像位图失败".to_string())?;

    CGContext::set_rgb_fill_color(Some(&context), 1.0, 1.0, 1.0, 1.0);
    CGContext::fill_rect(Some(&context), rect(0, 0, WIDTH, HEIGHT));
    CGContext::set_rgb_fill_color(Some(&context), 0.0, 0.0, 0.0, 1.0);

    unsafe {
        let font = CTFontCreateUIFontForLanguage(K_CT_FONT_UI_FONT_SYSTEM, 24.0, std::ptr::null());
        if font.is_null() {
            return Err("创建 CoreText 系统字体失败".to_string());
        }
        let keys = [kCTFontAttributeName];
        let values = [font];
        let attrs = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks as *const c_void,
            &kCFTypeDictionaryValueCallBacks as *const c_void,
        );
        if !attrs.is_null() {
            let ctx_ptr: *const c_void = (&*context as *const CGContext).cast();
            for (text, y) in [("Hello World", 62.0_f64), ("中文识别测试", 22.0_f64)] {
                let cf_str = CFStringCreateWithBytes(
                    std::ptr::null(),
                    text.as_ptr(),
                    text.len() as isize,
                    K_CF_STRING_ENCODING_UTF8,
                    false,
                );
                if !cf_str.is_null() {
                    let attr_str = CFAttributedStringCreate(std::ptr::null(), cf_str, attrs);
                    if !attr_str.is_null() {
                        let line = CTLineCreateWithAttributedString(attr_str);
                        if !line.is_null() {
                            CGContext::set_text_position(Some(&context), 16.0, y);
                            CTLineDraw(line, ctx_ptr);
                            CFRelease(line);
                        }
                        CFRelease(attr_str);
                    }
                    CFRelease(cf_str);
                }
            }
            CFRelease(attrs);
        }
        CFRelease(font);
    }

    CGBitmapContextCreateImage(Some(&context)).ok_or_else(|| "生成预热图像失败".to_string())
}

pub fn canvas_size(width: usize, height: usize) -> Result<(usize, usize), String> {
    if width == 0 || height == 0 {
        return Err("截图尺寸为空，请重新框选。".to_string());
    }
    let padded = width
        .checked_add(BORDER * 2)
        .zip(height.checked_add(BORDER * 2))
        .map(|(w, h)| (w.max(MIN_DIMENSION), h.max(MIN_DIMENSION)))
        .filter(|(w, h)| w.checked_mul(*h).is_some_and(|pixels| pixels <= MAX_PIXELS));
    padded.ok_or_else(|| "截图区域过大，请缩小框选范围后重试。".to_string())
}

fn rect(x: usize, y: usize, width: usize, height: usize) -> CGRect {
    CGRect {
        origin: CGPoint {
            x: x as _,
            y: y as _,
        },
        size: CGSize {
            width: width as _,
            height: height as _,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pads_small_captures_to_minimum_dimension() {
        assert_eq!(canvas_size(320, 24).unwrap(), (352, 128));
        assert_eq!(canvas_size(8, 8).unwrap(), (128, 128));
        assert!(canvas_size(0, 10).is_err());
    }

    #[test]
    fn samples_centered_region_border_and_fills_only_padding() {
        let mut buf = vec![255u8; 6 * 6 * 4];
        // 在中心 (2..4, 2..4) 填入深灰 (30, 40, 50)
        for y in 2..4 {
            for x in 2..4 {
                let idx = (y * 6 + x) * 4;
                buf[idx..idx + 4].copy_from_slice(&[30, 40, 50, 255]);
            }
        }
        let rgb = sample_region_border_rgb(&buf, 6, 2, 2, 2, 2);
        assert_eq!(rgb, (30, 40, 50));
        fill_padding_strips(&mut buf, 6, 6, 2, 2, 2, 2, [rgb.0, rgb.1, rgb.2, 255]);
        assert_eq!(&buf[0..4], &[30, 40, 50, 255]);
        assert_eq!(&buf[(5 * 6 + 5) * 4..(5 * 6 + 5) * 4 + 4], &[30, 40, 50, 255]);
    }

    #[test]
    fn renders_warmup_image_with_expected_dimensions() {
        let img = render_warmup_image().unwrap();
        let w = CGImage::width(Some(&img));
        let h = CGImage::height(Some(&img));
        assert_eq!((w, h), (240, 104));

        // 验证两行（上半区英文 + 下半区中文）均实际渲染了深色字形像素，而非空白画布
        let color_space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB })).unwrap();
        let bitmap_info = CGImageAlphaInfo::NoneSkipLast.0 | CGImageByteOrderInfo::Order32Big.0;
        let mut buf = vec![255u8; w * h * 4];
        let ctx = unsafe {
            CGBitmapContextCreate(
                buf.as_mut_ptr().cast(),
                w,
                h,
                8,
                w * 4,
                Some(&color_space),
                bitmap_info,
            )
        }
        .unwrap();
        CGContext::draw_image(Some(&ctx), rect(0, 0, w, h), Some(&img));

        let dark_in_rows = |rows: std::ops::Range<usize>| -> usize {
            let mut count = 0;
            for y in rows {
                for x in 0..w {
                    let idx = (y * w + x) * 4;
                    if buf[idx] < 128 && buf[idx + 1] < 128 && buf[idx + 2] < 128 {
                        count += 1;
                    }
                }
            }
            count
        };
        assert!(dark_in_rows(0..h / 2) > 50, "上半区英文预热行未绘制文字");
        assert!(dark_in_rows(h / 2..h) > 50, "下半区中文预热行未绘制文字");
    }
}
