//! macOS Apple Vision (`VNRecognizeTextRequest`) 原生文字识别。

#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{msg_send, AnyThread, ClassType};
use objc2_core_graphics::CGImage;
use objc2_core_image::{kCIContextUseSoftwareRenderer, CIContext};
use objc2_core_ml::MLCPUComputeDevice;
use objc2_foundation::{NSArray, NSBundle, NSDictionary, NSNumber, NSObjectProtocol, NSString};
use objc2_vision::{
    VNImageOptionCIContext, VNImageRequestHandler, VNRecognizeTextRequest,
    VNRequestTextRecognitionLevel,
};

use crate::OcrOutcome;

const QOS_CLASS_USER_INITIATED: u32 = 0x19;
const QOS_CLASS_DEFAULT: u32 = 0x15;
const MIN_WARM_E5_BUNDLES: usize = 3;
const E5RT_CACHE_MAX_DEPTH: usize = 6;

static VISION_WARMED: AtomicBool = AtomicBool::new(false);
static SAW_E5RT_CACHE: AtomicBool = AtomicBool::new(false);
static WARMUP_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct SharedCiContext(Retained<CIContext>);
// Apple 文档明确说明 CIContext 为不可变线程安全对象且创建开销高，应跨请求复用。
unsafe impl Send for SharedCiContext {}
unsafe impl Sync for SharedCiContext {}

static SOFTWARE_CI_CONTEXT: OnceLock<SharedCiContext> = OnceLock::new();
static SUPPORTED_LANGS_REV3: OnceLock<Vec<String>> = OnceLock::new();
static SUPPORTED_LANGS_REV2: OnceLock<Vec<String>> = OnceLock::new();

extern "C" {
    fn pthread_self() -> *mut c_void;
    fn pthread_get_qos_class_np(
        thread: *mut c_void,
        qos_class: *mut u32,
        relative_priority: *mut i32,
    ) -> i32;
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
}

/// 临时提升当前工作线程的 macOS QoS 等级，防止后台线程池或 App Nap
/// 把 Vision 推理与 ANECompilerService 降级到低速能效核（实测差异可达 4× 以上）。
struct QosGuard {
    prev_qos: Option<(u32, i32)>,
}

impl QosGuard {
    fn enter(target_qos: u32) -> Self {
        let mut prev_qos = 0u32;
        let mut prev_rel = 0i32;
        let saved = unsafe {
            if pthread_get_qos_class_np(pthread_self(), &mut prev_qos, &mut prev_rel) == 0 {
                Some((prev_qos, prev_rel))
            } else {
                None
            }
        };
        unsafe {
            let _ = pthread_set_qos_class_self_np(target_qos, 0);
        }
        Self { prev_qos: saved }
    }

    fn user_initiated() -> Self {
        Self::enter(QOS_CLASS_USER_INITIATED)
    }

    fn default_qos() -> Self {
        Self::enter(QOS_CLASS_DEFAULT)
    }
}

impl Drop for QosGuard {
    fn drop(&mut self) {
        if let Some((qos, rel)) = self.prev_qos {
            unsafe {
                let _ = pthread_set_qos_class_self_np(qos, rel);
            }
        }
    }
}

struct WarmupGuard;

impl WarmupGuard {
    fn try_acquire() -> Option<Self> {
        WARMUP_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for WarmupGuard {
    fn drop(&mut self) {
        WARMUP_IN_FLIGHT.store(false, Ordering::Release);
    }
}

pub fn recognize_file(path: &str) -> Result<OcrOutcome, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取截图失败: {e}"))?;
    recognize_bytes(&bytes)
}

pub fn recognize_bytes(bytes: &[u8]) -> Result<OcrOutcome, String> {
    let _qos = QosGuard::user_initiated();
    autoreleasepool(|_| {
        let image = super::image::prepare_png(bytes)?;
        let first_error = match recognize_once(&image, false) {
            Ok(text) if !text.trim().is_empty() => {
                mark_vision_warmed();
                return Ok(OcrOutcome::Text(text));
            }
            Ok(_) => {
                mark_vision_warmed();
                None
            }
            Err(error) => Some(error),
        };

        // 兼容回退：切换软件 CIContext + CPU 计算设备 + revision 2 再试一次
        match recognize_once(&image, true) {
            Ok(text) if !text.trim().is_empty() => Ok(OcrOutcome::Text(text)),
            Ok(_) => Ok(OcrOutcome::EmptyText),
            Err(second_error) => match first_error {
                Some(first) => Err(format!("OCR 识别及兼容重试失败: {first}; {second_error}")),
                None => Ok(OcrOutcome::EmptyText),
            },
        }
    })
}

/// 检查 Vision 模型或 macOS E5RT/ANE 编译缓存是否处于冷态（或已被系统缓存清理回收）。
pub fn needs_warmup() -> bool {
    if !VISION_WARMED.load(Ordering::Acquire) {
        return true;
    }
    if objc2::available!(macos = 14.0) {
        if let Some(cache_dir) = e5rt_cache_dir() {
            let dir_exists = cache_dir.is_dir();
            if dir_exists || SAW_E5RT_CACHE.load(Ordering::Acquire) {
                return count_non_empty_e5_files(&cache_dir, 0, MIN_WARM_E5_BUNDLES)
                    < MIN_WARM_E5_BUNDLES;
            }
        }
    }
    false
}

/// 预热 Apple Vision 文本识别管线（同时覆盖检测器、拉丁与 CJK 识别器 E5RT 缓存）。
/// 若缓存已完整热身或已有预热在进行中，立即跳过。
pub fn warmup_if_needed(interactive: bool) {
    if !needs_warmup() {
        return;
    }
    let Some(_guard) = WarmupGuard::try_acquire() else {
        return;
    };
    if !needs_warmup() {
        return;
    }

    let _qos = if interactive {
        QosGuard::user_initiated()
    } else {
        QosGuard::default_qos()
    };

    autoreleasepool(|_| {
        if let Ok(img) = super::image::render_warmup_image() {
            if recognize_once(&img, false).is_ok() {
                mark_vision_warmed();
            }
        }
    });
}

/// 在用户开始交互式框选截图时并行触发预热（仅当检测到冷态或 E5RT 缓存被清时启动），
/// 将用户拖选区域的 2~4 秒与 Vision 模型初始化/重编重叠。
pub fn spawn_parallel_warmup_if_needed() {
    if !needs_warmup() || WARMUP_IN_FLIGHT.load(Ordering::Acquire) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("ttree-ocr-warmup".to_string())
        .spawn(|| warmup_if_needed(true));
}

fn mark_vision_warmed() {
    VISION_WARMED.store(true, Ordering::Release);
    if objc2::available!(macos = 14.0) && !SAW_E5RT_CACHE.load(Ordering::Acquire) {
        if let Some(cache_dir) = e5rt_cache_dir() {
            if count_non_empty_e5_files(&cache_dir, 0, 1) >= 1 {
                SAW_E5RT_CACHE.store(true, Ordering::Release);
            }
        }
    }
}

fn e5rt_cache_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let cache_subdir = autoreleasepool(|_| {
        NSBundle::mainBundle()
            .bundleIdentifier()
            .map(|id| id.to_string())
    })
    .filter(|s| !s.is_empty())
    .or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
    })?;
    Some(
        PathBuf::from(home)
            .join("Library/Caches")
            .join(cache_subdir)
            .join("com.apple.e5rt.e5bundlecache"),
    )
}

fn count_non_empty_e5_files(dir: &Path, depth: usize, limit: usize) -> usize {
    if depth > E5RT_CACHE_MAX_DEPTH || limit == 0 {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut found = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            found += count_non_empty_e5_files(&path, depth + 1, limit - found);
        } else if ft.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("e5")
            && entry.metadata().is_ok_and(|m| m.len() > 0)
        {
            found += 1;
        }
        if found >= limit {
            break;
        }
    }
    found
}

fn shared_software_ci_context() -> &'static CIContext {
    &SOFTWARE_CI_CONTEXT
        .get_or_init(|| unsafe {
            let software = NSNumber::numberWithBool(true);
            let values: [&AnyObject; 1] = [&software];
            let context_options =
                NSDictionary::from_slices(&[kCIContextUseSoftwareRenderer], &values);
            SharedCiContext(CIContext::contextWithOptions(Some(&context_options)))
        })
        .0
}

pub(crate) fn recognize_once(image: &CGImage, compatibility: bool) -> Result<String, String> {
    let result = autoreleasepool(|_| unsafe {
        let request: Retained<VNRecognizeTextRequest> = VNRecognizeTextRequest::new();
        configure_request(&request, compatibility)?;

        let options = if compatibility || objc2::available!(macos = 27.0) {
            let context = shared_software_ci_context();
            let values: [&AnyObject; 1] = [context];
            NSDictionary::from_slices(&[VNImageOptionCIContext], &values)
        } else {
            NSDictionary::new()
        };

        let handler = VNImageRequestHandler::initWithCGImage_options(
            VNImageRequestHandler::alloc(),
            image,
            &options,
        );

        let requests = NSArray::from_retained_slice(&[Retained::into_super(Retained::into_super(
            request.clone(),
        ))]);
        handler.performRequests_error(&requests).map_err(|e| {
            format!(
                "OCR 执行失败: {e}（图像 {}×{}，{} bit）",
                CGImage::width(Some(image)),
                CGImage::height(Some(image)),
                CGImage::bits_per_component(Some(image)),
            )
        })?;

        Ok(collect_text(&request))
    });

    if result.is_err() {
        // macOS 27 的 Vision `-[VNCRImageReaderDetector isCRImageReaderViableAfterError:]` 仍比对旧版
        // `CRImageReaderErrorDomain`，未能识别 Swift 桥接的 `TextRecognition.CRImageReaderError`，
        // 导致 `VNSession.globalSession` 永久缓存失效的 `CRImageReader` 与底层 `E5RTProgramLibrary` 共享资源。
        // 在请求关联对象释放并排出 autoreleasepool 后主动清理 `VNSession` 缓存，使后续重试重建模型实例。
        release_vision_cached_resources();
    }

    result
}

fn release_vision_cached_resources() {
    autoreleasepool(|_| unsafe {
        let Some(session_cls) = AnyClass::get(c"VNSession") else {
            return;
        };
        let session: *mut AnyObject = msg_send![session_cls, globalSession];
        if !session.is_null() {
            let _: () = msg_send![session, releaseCachedResources];
        }
    });
}

fn supported_language_codes(
    request: &VNRecognizeTextRequest,
    revision: usize,
) -> Result<&'static [String], String> {
    let slot = if revision >= 3 {
        &SUPPORTED_LANGS_REV3
    } else {
        &SUPPORTED_LANGS_REV2
    };
    if let Some(cached) = slot.get() {
        return Ok(cached.as_slice());
    }
    let supported = unsafe {
        if objc2::available!(macos = 12.0) {
            request.supportedRecognitionLanguagesAndReturnError()
        } else {
            #[allow(deprecated)]
            VNRecognizeTextRequest::supportedRecognitionLanguagesForTextRecognitionLevel_revision_error(
                VNRequestTextRecognitionLevel::Accurate,
                revision,
            )
        }
    }
    .map_err(|error| format!("读取 OCR 支持语言失败: {error}"))?;

    let codes: Vec<String> = supported.iter().map(|code| code.to_string()).collect();
    let _ = slot.set(codes);
    Ok(slot.get().map(Vec::as_slice).unwrap_or(&[]))
}

fn configure_request(request: &VNRecognizeTextRequest, compatibility: bool) -> Result<(), String> {
    request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
    request.setUsesLanguageCorrection(!compatibility);

    let revision = if !compatibility && objc2::available!(macos = 13.0) {
        3
    } else {
        2
    };
    unsafe {
        request.setRevision(revision);
        // 关键修复：不再将 preferBackgroundProcessing 设为 true，保证菜单栏隐藏窗口状态下拥有前台级识别优先级
        request.setPreferBackgroundProcessing(false);
    }
    if objc2::available!(macos = 13.0) {
        request.setAutomaticallyDetectsLanguage(!compatibility);
    }

    let supported_codes = supported_language_codes(request, revision)?;
    let languages: Vec<Retained<NSString>> = preferred_languages(supported_codes, revision)
        .into_iter()
        .map(NSString::from_str)
        .collect();
    if !languages.is_empty() {
        request.setRecognitionLanguages(&NSArray::from_retained_slice(&languages));
    }

    if compatibility || objc2::available!(macos = 27.0) {
        configure_cpu(request)?;
    }
    Ok(())
}

fn configure_cpu(request: &VNRecognizeTextRequest) -> Result<(), String> {
    unsafe {
        if objc2::available!(macos = 14.0) {
            let stages = request
                .supportedComputeStageDevicesAndReturnError()
                .map_err(|error| format!("读取 OCR 计算设备失败: {error}"))?;
            let mut assigned = false;
            for stage in stages.allKeys().iter() {
                if let Some(devices) = stages.objectForKey(&stage) {
                    if let Some(cpu) = devices
                        .iter()
                        .find(|device| device.isKindOfClass(MLCPUComputeDevice::class()))
                    {
                        request.setComputeDevice_forComputeStage(Some(&cpu), &stage);
                        assigned = true;
                    }
                }
            }
            if !assigned {
                return Err("此 OCR 模型没有可用的 CPU 计算设备".to_string());
            }
        } else {
            #[allow(deprecated)]
            request.setUsesCPUOnly(true);
        }
    }
    Ok(())
}

fn preferred_languages(supported: &[String], revision: usize) -> Vec<&str> {
    let candidates: &[&str] = if revision >= 3 {
        &[
            "zh-Hans", "zh-Hant", "en-US", "ja-JP", "ko-KR", "fr-FR", "de-DE", "es-ES", "ru-RU",
        ]
    } else {
        // revision 2 中文模型仅允许与 en-US 组合
        &["zh-Hans", "zh-Hant", "en-US"]
    };
    candidates
        .iter()
        .copied()
        .filter(|code| supported.iter().any(|s| s.as_str() == *code))
        .collect()
}

unsafe fn collect_text(request: &VNRecognizeTextRequest) -> String {
    let Some(observations) = request.results() else {
        return String::new();
    };
    let mut lines: Vec<String> = Vec::new();
    for obs in observations.iter() {
        let candidates = obs.topCandidates(1);
        if let Some(top) = candidates.firstObject() {
            lines.push(top.string().to_string());
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configures_foreground_priority_and_auto_language_detection() {
        let request = VNRecognizeTextRequest::new();
        configure_request(&request, false).unwrap();
        assert!(unsafe { !request.preferBackgroundProcessing() });
        if objc2::available!(macos = 13.0) {
            assert!(request.automaticallyDetectsLanguage());
        }
    }

    #[test]
    fn releases_vision_cached_resources_safely() {
        release_vision_cached_resources();
    }

    #[test]
    fn counts_non_empty_e5_files_and_detects_empty_evicted_dirs() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("26B131/abc/H16C.bundle");
        std::fs::create_dir_all(nested.join("main_1024/main_ane")).unwrap();
        assert_eq!(count_non_empty_e5_files(root.path(), 0, 3), 0);

        // 0 字节文件不应算作有效缓存
        std::fs::write(nested.join("empty.e5"), b"").unwrap();
        assert_eq!(count_non_empty_e5_files(root.path(), 0, 3), 0);

        std::fs::write(nested.join("H16C.e5"), b"compiled-e5-bundle").unwrap();
        assert_eq!(count_non_empty_e5_files(root.path(), 0, 3), 1);
    }

    #[test]
    fn qos_guard_elevates_and_restores_thread_qos() {
        let mut before = 0u32;
        let mut rel = 0i32;
        unsafe {
            assert_eq!(
                pthread_get_qos_class_np(pthread_self(), &mut before, &mut rel),
                0
            );
        }
        {
            let _guard = QosGuard::user_initiated();
            let mut inside = 0u32;
            let mut inside_rel = 0i32;
            unsafe {
                assert_eq!(
                    pthread_get_qos_class_np(pthread_self(), &mut inside, &mut inside_rel),
                    0
                );
            }
            assert_eq!(inside, QOS_CLASS_USER_INITIATED);
        }
        let mut after = 0u32;
        let mut after_rel = 0i32;
        unsafe {
            assert_eq!(
                pthread_get_qos_class_np(pthread_self(), &mut after, &mut after_rel),
                0
            );
        }
        assert_eq!(after, before);
    }

    #[test]
    #[ignore = "触发真实 Apple Vision 与 E5RT/ANE 编译，按需手工运行验证端到端预热效果"]
    fn warmup_recognizes_both_english_and_chinese_and_speeds_up_subsequent_calls() {
        let img = crate::image::render_warmup_image().unwrap();
        let text = recognize_once(&img, false).unwrap();
        assert!(
            text.contains("Hello") && text.contains("中文"),
            "预热图应同时包含可识别的英文与中文行，实际识别: {text:?}"
        );

        let t0 = std::time::Instant::now();
        let text2 = recognize_once(&img, false).unwrap();
        let warm_ms = t0.elapsed().as_millis();
        assert!(text2.contains("Hello") && text2.contains("中文"));
        assert!(
            warm_ms < 2000,
            "热身后识别单张微型图不应超时，实际耗时 {warm_ms} ms"
        );
    }
}
