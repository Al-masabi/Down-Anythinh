use anythinh_core::{discover_media, discover_playlist, download_direct, download_hls, DownloadJob, DownloadQueue, JobState, MediaCandidate, TransferLimiter};
use eframe::egui;
use std::{collections::HashMap, path::PathBuf, sync::{atomic::{AtomicU64, Ordering}, Arc, mpsc::{self, Receiver, Sender}}, time::Instant};

#[cfg(target_os = "android")]
static SAF_CALLBACK: std::sync::OnceLock<std::sync::Mutex<Option<Sender<(String, bool)>>>> = std::sync::OnceLock::new();
use tokio::{runtime::Runtime, task::JoinHandle};

mod arabic;

fn ar(text: &str) -> String { arabic::shape_arabic(text) }

fn localized_error(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("invalid url") || lower.contains("valid http") {
        "الرابط غير صالح؛ استخدم رابط HTTP أو HTTPS مباشرًا.".into()
    } else if lower.contains("404") || lower.contains("not found") {
        "تعذّر العثور على الملف المطلوب على الخادم.".into()
    } else if lower.contains("401") || lower.contains("403") || lower.contains("forbidden") {
        "رفض الخادم الوصول إلى هذا الملف؛ قد يتطلب تسجيل دخول.".into()
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "انتهت مهلة الاتصال. تحقق من الإنترنت ثم أعد المحاولة.".into()
    } else if lower.contains("encrypted hls") {
        "قائمة HLS المشفّرة غير مدعومة حاليًا.".into()
    } else if lower.contains("live playlist") {
        "البث الحي غير مدعوم؛ جرّب قائمة فيديو مكتملة.".into()
    } else {
        format!("تعذّر إكمال العملية. التفاصيل التقنية: {error}")
    }
}

fn configure_context(cc: &eframe::CreationContext<'_>) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "noto_naskh_arabic".into(),
        egui::FontData::from_static(include_bytes!("../assets/NotoNaskhArabic.ttf")).into(),
    );
    fonts.families.get_mut(&egui::FontFamily::Proportional)
        .expect("egui proportional font family missing")
        .insert(0, "noto_naskh_arabic".into());
    cc.egui_ctx.set_fonts(fonts);
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = egui::Color32::from_rgb(12, 19, 32);
    visuals.window_fill = egui::Color32::from_rgb(20, 29, 45);
    visuals.extreme_bg_color = egui::Color32::from_rgb(8, 13, 23);
    visuals.widgets.noninteractive.bg_fill = egui::Color32::from_rgb(23, 34, 52);
    visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(27, 43, 62);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(35, 68, 83);
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(20, 120, 112);
    visuals.selection.bg_fill = egui::Color32::from_rgb(13, 148, 136);
    visuals.selection.stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    cc.egui_ctx.set_visuals(visuals);
}

struct Finished { id: u64, result: Result<DownloadJob, String> }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppTab { Home, Downloads, Settings }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DownloadFilter { All, Active, Completed, Failed }

pub struct AnythinhApp {
    active_tab: AppTab,
    download_filter: DownloadFilter,
    download_query: String,
    runtime: Runtime,
    queue: DownloadQueue,
    queue_file: PathBuf,
    download_dir: PathBuf,
    url_input: String,
    status: String,
    receiver: Receiver<Finished>,
    sender: Sender<Finished>,
    progress: HashMap<u64, Arc<AtomicU64>>,
    speed_samples: HashMap<u64, (u64, Instant)>,
    speeds: HashMap<u64, u64>,
    tasks: HashMap<u64, JoinHandle<()>>,
    active_paths: HashMap<u64, Arc<std::sync::Mutex<Option<PathBuf>>>>,
    limiter: TransferLimiter,
    media_candidates: Vec<MediaCandidate>,
    extract_receiver: Receiver<Result<Vec<MediaCandidate>, String>>,
    extract_sender: Sender<Result<Vec<MediaCandidate>, String>>,
    extraction_in_progress: bool,
    #[cfg(target_os = "android")]
    android_app: Option<winit::platform::android::activity::AndroidApp>,
    #[cfg(target_os = "android")]
    saf_receiver: Receiver<(String, bool)>,
    #[cfg(target_os = "android")]
    saf_sender: Sender<(String, bool)>,
    #[cfg(target_os = "android")]
    selected_saf_uri: Option<String>,
    #[cfg(target_os = "android")]
    last_wifi_check: Instant,
}

impl AnythinhApp {
    pub fn new() -> Self {
        let base = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        Self::with_directories(base.clone(), base.join("Downloads"))
    }

    pub fn from_creation_context(cc: &eframe::CreationContext<'_>) -> Self {
        configure_context(cc);
        Self::new()
    }

    #[cfg(target_os = "android")]
    fn from_android_context(
        cc: &eframe::CreationContext<'_>,
        app_data: PathBuf,
        downloads: PathBuf,
        android_app: winit::platform::android::activity::AndroidApp,
    ) -> Self {
        configure_context(cc);
        let mut instance = Self::with_directories(app_data, downloads);
        instance.android_app = Some(android_app);
        instance
    }

    fn with_directories(app_data_dir: PathBuf, download_dir: PathBuf) -> Self {
        let runtime = Runtime::new().expect("Tokio runtime could not be initialized");
        let app_dir = app_data_dir.join(".anythinh");
        let queue_file = app_dir.join("queue.json");
        let queue = runtime.block_on(DownloadQueue::load(&queue_file)).unwrap_or_default();
        let (sender, receiver) = mpsc::channel();
        let (extract_sender, extract_receiver) = mpsc::channel();
        #[cfg(target_os = "android")]
        let (saf_sender, saf_receiver) = mpsc::channel();
        let max = queue.preferences.max_concurrent;
        #[cfg(target_os = "android")]
        let selected_saf_uri = queue.preferences.default_directory.clone();
        #[cfg(target_os = "android")]
        {
            *SAF_CALLBACK.get_or_init(|| std::sync::Mutex::new(None)).lock().unwrap() = Some(saf_sender.clone());
        }
        Self { runtime, queue, queue_file, download_dir, url_input: String::new(), active_tab: AppTab::Home, download_filter: DownloadFilter::All, download_query: String::new(),
            status: "ألصق رابط ملف مباشرًا للبدء".into(), receiver, sender,
            progress: HashMap::new(), speed_samples: HashMap::new(), speeds: HashMap::new(), tasks: HashMap::new(), active_paths: HashMap::new(), limiter: TransferLimiter::new(max),
            media_candidates: Vec::new(), extract_receiver, extract_sender, extraction_in_progress: false,
            #[cfg(target_os = "android")]
            android_app: None,
            #[cfg(target_os = "android")]
            saf_receiver,
            #[cfg(target_os = "android")]
            saf_sender,
            #[cfg(target_os = "android")]
            selected_saf_uri,
            #[cfg(target_os = "android")]
            last_wifi_check: Instant::now(),
        }
    }

    fn persist(&mut self) {
        if let Err(error) = self.runtime.block_on(self.queue.save(&self.queue_file)) {
            self.status = localized_error(&format!("تعذر حفظ قائمة التنزيلات: {error}"));
        }
    }

    fn start(&mut self, id: u64) {
        let entry = match self.queue.entries.iter().find(|entry| entry.id == id) {
            Some(entry) => entry.clone(),
            None => return,
        };
        #[cfg(target_os = "android")]
        if self.queue.preferences.wifi_only {
            let connected = self.android_app.as_ref()
                .and_then(|app| android_wifi_connected(app).ok()).unwrap_or(false);
            if !connected {
                self.status = "إعداد Wi-Fi فقط مفعّل؛ اتصل بشبكة Wi-Fi لاستئناف التنزيل.".into();
                return;
            }
        }
        if self.queue.mark_downloading(id).is_err() { return; }
        let progress = Arc::new(AtomicU64::new(entry.received_bytes));
        self.progress.insert(id, progress.clone());
        self.speed_samples.insert(id, (entry.received_bytes, Instant::now()));
        self.speeds.remove(&id);
        let sender = self.sender.clone();
        let limiter = self.limiter.clone();
        let directory = self.download_dir.clone();
        let url = entry.url;
        #[cfg(target_os = "android")]
        let copy_directory = directory.clone();
        #[cfg(target_os = "android")]
        let saf_uri = self.selected_saf_uri.clone();
        #[cfg(target_os = "android")]
        let android_app = self.android_app.clone();
        let duplicate_name = self.queue.entries.iter().filter(|item| item.filename == entry.filename).count() > 1;
        let filename = if duplicate_name { disambiguated_name(&entry.filename, id) } else { entry.filename };
        let previous_path = self.active_paths.get(&id)
            .and_then(|path| path.lock().ok().and_then(|guard| guard.clone()));
        let path_tracker = Arc::new(std::sync::Mutex::new(previous_path));
        let task_path_tracker = path_tracker.clone();
        self.active_paths.insert(id, path_tracker);
        let task = self.runtime.spawn(async move {
            let is_hls = filename.to_ascii_lowercase().contains(".m3u8");
            let outcome: Result<(DownloadJob, PathBuf), String> = async {
                let _permit = limiter.acquire().await.map_err(|error| error.to_string())?;
                tokio::fs::create_dir_all(&directory).await.map_err(|error| error.to_string())?;
                let output_name = if is_hls {
                    format!("{}.ts", std::path::Path::new(&filename).file_stem().and_then(|name| name.to_str()).unwrap_or("video"))
                } else { filename.clone() };
                let destination = unique_destination(&directory, &output_name).await;
                if let Ok(mut tracked) = task_path_tracker.lock() {
                    *tracked = Some(destination.clone());
                }
                let job = if is_hls {
                    download_hls(&url, destination.clone(), progress).await.map_err(|error| error.to_string())?
                } else {
                    download_direct(&url, destination.clone(), progress).await.map_err(|error| error.to_string())?
                };
                Ok((job, destination))
            }.await;
            #[cfg(target_os = "android")]
            let result = {
                match (outcome, saf_uri.as_deref(), android_app.as_ref()) {
                    (Ok((job, downloaded_path)), Some(tree_uri), Some(app)) => {
                        // HLS may replace the destination extension when it contains an init map.
                        // Direct downloads keep their destination path even when Content-Disposition
                        // supplies a different display filename.
                        let path = if is_hls {
                            copy_directory.join(&job.filename)
                        } else {
                            downloaded_path
                        };
                        match copy_android_file_to_tree(app, tree_uri, &path, &job.filename) {
                            Ok(true) => { let _ = std::fs::remove_file(path); Ok(job) }
                            Ok(false) => Err("تعذر نسخ الملف إلى المجلد المختار؛ بقيت النسخة في مجلد التطبيق.".into()),
                            Err(error) => Err(format!("فشل حفظ النسخة في المجلد المختار: {error}")),
                        }
                    }
                    (Ok((job, _)), _, _) => Ok(job),
                    (Err(error), _, _) => Err(error),
                }
            };
            #[cfg(not(target_os = "android"))]
            let result = outcome.map(|(job, _)| job);
            let _ = sender.send(Finished { id, result });
        });
        self.tasks.insert(id, task);
        self.status = "بدأ التنزيل".into();
        self.persist();
    }

    fn pause_download(&mut self, id: u64) {
        if let Some(task) = self.tasks.remove(&id) { task.abort(); }
        self.progress.remove(&id);
        self.speed_samples.remove(&id);
        self.speeds.remove(&id);
        if self.queue.mark_queued(id).is_ok() {
            self.status = "أُوقف التنزيل مؤقتًا؛ يمكن استئنافه لاحقًا".into();
            self.persist();
        }
    }

    fn cancel_download(&mut self, id: u64) {
        if let Some(task) = self.tasks.remove(&id) { task.abort(); }
        self.progress.remove(&id);
        self.speed_samples.remove(&id);
        self.speeds.remove(&id);
        let tracked = self.active_paths.remove(&id)
            .and_then(|path| path.lock().ok().and_then(|guard| guard.clone()));
        let fallback = self.queue.entries.iter().find(|entry| entry.id == id).map(|entry| {
            let duplicate = self.queue.entries.iter().filter(|item| item.filename == entry.filename).count() > 1;
            let name = if duplicate { disambiguated_name(&entry.filename, id) } else { entry.filename.clone() };
            let output_name = if name.to_ascii_lowercase().contains(".m3u8") {
                format!("{}.ts", std::path::Path::new(&name).file_stem().and_then(|part| part.to_str()).unwrap_or("video"))
            } else { name };
            self.download_dir.join(output_name)
        });
        let cleanup = tracked.or(fallback).map(|path| remove_partial_download(&path));
        let removed = self.queue.remove(id).is_ok();
        if removed {
            self.status = match cleanup {
                Some(Err(error)) => format!("أُلغيت المهمة، لكن تعذر حذف الملف الجزئي: {error}"),
                _ => "أُلغيت المهمة وحُذف الملف الجزئي إن وُجد.".into(),
            };
            self.persist();
        }
    }

    fn collect_finished(&mut self) {
        #[cfg(target_os = "android")]
        if self.queue.preferences.wifi_only && self.last_wifi_check.elapsed() >= std::time::Duration::from_secs(1) {
            self.last_wifi_check = Instant::now();
            let connected = self.android_app.as_ref()
                .and_then(|app| android_wifi_connected(app).ok()).unwrap_or(false);
            if !connected {
                let running: Vec<u64> = self.queue.entries.iter()
                    .filter(|entry| entry.state == JobState::Downloading)
                    .map(|entry| entry.id).collect();
                if !running.is_empty() {
                    for id in running { self.pause_download(id); }
                    self.status = "انقطع اتصال Wi-Fi؛ أُوقفت التنزيلات مؤقتًا. اتصل بالشبكة ثم استأنفها من القائمة.".into();
                }
            }
        }
        #[cfg(target_os = "android")]
        while let Ok((uri, permission_persisted)) = self.saf_receiver.try_recv() {
            if permission_persisted {
                self.selected_saf_uri = Some(uri.clone());
                self.queue.preferences.default_directory = Some(uri);
                self.status = "تم حفظ إذن المجلد؛ ستُنسخ الملفات المكتملة إليه بعد التنزيل.".into();
                self.persist();
            } else {
                self.status = "لم يستطع Android حفظ إذن الوصول للمجلد؛ لم يتم تغيير مجلد التنزيل.".into();
            }
        }
        while let Ok(result) = self.extract_receiver.try_recv() {
            self.extraction_in_progress = false;
            match result {
                Ok(candidates) => {
                    let count = candidates.len();
                    self.media_candidates = candidates;
                    self.status = if count == 0 { "لم يُعثر على وسائط مباشرة في الصفحة؛ قد لا يكون الموقع مدعومًا.".into() }
                        else { format!("عُثر على {count} مصدر وسائط مباشر") };
                }
                Err(error) => self.status = localized_error(&error),
            }
        }
        while let Ok(finished) = self.receiver.try_recv() {
            if !self.queue.entries.iter().any(|entry| entry.id == finished.id) {
                self.tasks.remove(&finished.id);
                self.progress.remove(&finished.id);
                self.speed_samples.remove(&finished.id);
                self.speeds.remove(&finished.id);
                self.active_paths.remove(&finished.id);
                continue;
            }
            self.tasks.remove(&finished.id);
            self.progress.remove(&finished.id);
            self.speed_samples.remove(&finished.id);
            self.speeds.remove(&finished.id);
            if finished.result.is_ok() { self.active_paths.remove(&finished.id); }
            match finished.result {
                Ok(job) => {
                    let _ = self.queue.mark_completed(finished.id, job.received_bytes, job.total_bytes);
                    self.status = format!("اكتمل تنزيل {}", job.filename);
                }
                Err(error) => {
                    let _ = self.queue.mark_failed(finished.id, error.clone());
                    self.status = localized_error(&error);
                }
            }
            self.persist();
        }
        let now = Instant::now();
        for entry in &mut self.queue.entries {
            if entry.state == JobState::Downloading {
                if let Some(counter) = self.progress.get(&entry.id) {
                    let received = counter.load(Ordering::Relaxed);
                    entry.received_bytes = received;
                    if let Some((sample_bytes, sampled_at)) = self.speed_samples.get(&entry.id).copied() {
                        let elapsed = now.duration_since(sampled_at).as_secs_f64();
                        if elapsed >= 1.0 {
                            let speed = (received.saturating_sub(sample_bytes) as f64 / elapsed) as u64;
                            self.speeds.insert(entry.id, speed);
                            self.speed_samples.insert(entry.id, (received, now));
                        }
                    } else {
                        self.speed_samples.insert(entry.id, (received, now));
                    }
                }
            }
        }
    }
}

impl Default for AnythinhApp {
    fn default() -> Self { Self::new() }
}

impl eframe::App for AnythinhApp {
    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.collect_finished();
        root_ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
        egui::CentralPanel::default().show(root_ui, |ui| {
            let width = ui.available_width().max(160.0);
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(width - 16.0);
                ui.label(egui::RichText::new("ANYTHINH")
                    .size(11.0).strong().color(egui::Color32::from_rgb(45, 212, 191)));
                ui.add_space(3.0);
                ui.label(egui::RichText::new(ar("مدير التنزيلات"))
                    .size(24.0).strong().color(egui::Color32::from_rgb(241, 245, 249)));
                ui.label(egui::RichText::new(ar("تنزيلاتك، مرتبة وبسيطة"))
                    .color(egui::Color32::from_rgb(166, 180, 199)));
            });
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut self.active_tab, AppTab::Home, ar("الرئيسية"));
                ui.selectable_value(&mut self.active_tab, AppTab::Downloads, ar(&format!("التنزيلات ({})", self.queue.entries.len())));
                ui.selectable_value(&mut self.active_tab, AppTab::Settings, ar("الإعدادات"));
            });
            ui.add_space(8.0);
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                if self.active_tab == AppTab::Home {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(width - 16.0);
                    ui.label(egui::RichText::new(ar("أضف رابطًا مباشرًا")).size(17.0).strong());
                    ui.add_space(6.0);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.url_input)
                            .hint_text("https://example.com/video.mp4")
                            .desired_width((width - 44.0).max(120.0))
                            .margin(egui::Margin::symmetric(12, 10)));
                    });
                    ui.label(egui::RichText::new(ar("اضغط للكتابة، أو اضغط مطولًا للصق رابطًا"))
                        .small().color(egui::Color32::from_rgb(148, 163, 184)));
                    ui.add_space(6.0);
                    #[cfg(target_os = "android")]
                    if ui.button(ar("لصق من الحافظة")).clicked() {
                        match self.android_app.as_ref().map(read_android_clipboard) {
                            Some(Ok(Some(text))) if !text.trim().is_empty() => {
                                self.url_input = text.trim().to_owned();
                                self.status = "تم لصق الرابط من الحافظة.".into();
                            }
                            Some(Ok(_)) => self.status = "الحافظة فارغة أو لا تحتوي نصًا.".into(),
                            Some(Err(error)) => self.status = format!("تعذر قراءة الحافظة: {error}"),
                            None => self.status = "الحافظة غير متاحة.".into(),
                        }
                    }
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if ui.add_sized([ui.available_width().min(180.0), 40.0],
                            egui::Button::new(ar("إضافة وتنزيل")).fill(egui::Color32::from_rgb(13, 148, 136))).clicked()
                        {
                            let url = self.url_input.trim().to_owned();
                            if !url.is_empty() {
                                match self.queue.add_unique(&url) {
                                    Ok((id, true)) => { self.url_input.clear(); self.persist(); self.start(id); }
                                    Ok((_, false)) => self.status = "هذا الرابط موجود مسبقًا في قائمة التنزيلات.".into(),
                                    Err(error) => self.status = format!("الرابط غير صالح: {error}"),
                                }
                            }
                        }
                        if ui.add_enabled_ui(!self.extraction_in_progress, |ui| {
                            ui.add_sized([ui.available_width().min(150.0), 40.0],
                                egui::Button::new(ar(if self.extraction_in_progress { "جارٍ الفحص…" } else { "فحص الصفحة" })))
                        }).inner.clicked()
                        {
                            let page_url = self.url_input.trim().to_owned();
                            if page_url.is_empty() { self.status = "أدخل رابط صفحة أولًا.".into(); }
                            else {
                                self.status = "جارٍ فحص الصفحة أو قائمة الروابط…".into();
                                self.extraction_in_progress = true;
                                self.media_candidates.clear();
                                let sender = self.extract_sender.clone();
                                self.runtime.spawn(async move {
                                    let page_path = page_url.split('?').next().unwrap_or(&page_url).to_ascii_lowercase();
                                    let is_link_playlist = [".m3u", ".pls", ".xspf"].iter()
                                        .any(|ext| page_path.ends_with(ext));
                                    let result = if is_link_playlist {
                                        discover_playlist(&page_url).await.map_err(|e| e.to_string())
                                    } else {
                                        discover_media(&page_url).await.map_err(|e| e.to_string())
                                    };
                                    let _ = sender.send(result);
                                });
                            }
                        }
                    });
                });
                ui.add_space(8.0);

                if !self.media_candidates.is_empty() {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(width - 16.0);
                        ui.label(egui::RichText::new(ar("مصادر الوسائط التي عُثر عليها")).strong());
                        let candidates = self.media_candidates.clone();
                        ui.horizontal_wrapped(|ui| {
                            ui.label(ar(&format!("{} عنصرًا", candidates.len())));
                            if ui.button(ar("إضافة الكل إلى التنزيلات")).clicked() {
                                let mut ids = Vec::new();
                                let mut duplicates = 0;
                                for candidate in &candidates {
                                    match self.queue.add_unique(&candidate.url) {
                                        Ok((id, true)) => ids.push(id),
                                        Ok((_, false)) => duplicates += 1,
                                        Err(_) => {}
                                    }
                                }
                                self.persist();
                                for id in ids { self.start(id); }
                                if duplicates > 0 { self.status = format!("تم تجاوز {duplicates} رابط مكرر موجود مسبقًا."); }
                            }
                        });
                        for candidate in candidates {
                            ui.separator();
                            ui.label(ar(&candidate.title));
                            ui.add(egui::Label::new(egui::RichText::new(&candidate.url).small()).wrap());
                            if ui.button(ar("أضف للتنزيل")).clicked() {
                                match self.queue.add_unique(&candidate.url) {
                                    Ok((id, true)) => { self.persist(); self.start(id); }
                                    Ok((_, false)) => self.status = "هذا الرابط موجود مسبقًا في قائمة التنزيلات.".into(),
                                    Err(error) => self.status = localized_error(&error.to_string()),
                                }
                            }
                        }
                    });
                    ui.add_space(8.0);
                }
                }

                if self.active_tab == AppTab::Settings {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(width - 16.0);
                    ui.label(egui::RichText::new(ar("إعدادات التنزيل")).strong());
                    ui.add_space(4.0);
                    let running = self.queue.entries.iter()
                        .filter(|entry| entry.state == JobState::Downloading).count();
                    let mut max = self.queue.preferences.max_concurrent;
                    ui.horizontal_wrapped(|ui| {
                        ui.label(ar("التنزيلات المتزامنة"));
                        if ui.add_enabled(running == 0, egui::Slider::new(&mut max, 1..=10)).changed() {
                            self.queue.set_max_concurrent(max);
                            self.limiter = TransferLimiter::new(max);
                            self.persist();
                        }
                    });
                    #[cfg(target_os = "android")]
                    if ui.checkbox(&mut self.queue.preferences.wifi_only, ar("التنزيل عبر Wi-Fi فقط")).changed() {
                        self.last_wifi_check = Instant::now();
                        self.persist();
                        self.status = if self.queue.preferences.wifi_only {
                            "سيبدأ التنزيل أو يستمر فقط عند اتصال Wi-Fi.".into()
                        } else {
                            "تم إيقاف قيد Wi-Fi فقط.".into()
                        };
                    }
                    #[cfg(target_os = "android")]
                    ui.label(egui::RichText::new(ar("عند انقطاع Wi-Fi تُوقف المهام مؤقتًا؛ استأنفها بعد عودة الاتصال.")).small()
                        .color(egui::Color32::from_rgb(148, 163, 184)));
                    ui.add_space(4.0);
                    ui.label(ar("مجلد الحفظ"));
                    #[cfg(target_os = "android")]
                    if ui.button(ar("اختيار مجلد عام (SAF)")).clicked() {
                        match self.android_app.as_ref().map(open_android_directory_picker) {
                            Some(Ok(())) => self.status = "اختر مجلدًا من نافذة النظام…".into(),
                            Some(Err(error)) => self.status = format!("تعذر فتح اختيار المجلد: {error}"),
                            None => self.status = "خدمة Android غير متاحة.".into(),
                        }
                    }
                    #[cfg(target_os = "android")]
                    if let Some(uri) = self.selected_saf_uri.clone() {
                        ui.label(ar("مجلد الحفظ العام محفوظ ومتاح."));
                        if ui.add_enabled(running == 0, egui::Button::new(ar("إلغاء استخدام المجلد العام"))).clicked() {
                            match self.android_app.as_ref().map(|app| release_android_directory_permission(app, &uri)) {
                                Some(Ok(true)) => {
                                    self.selected_saf_uri = None;
                                    self.queue.preferences.default_directory = None;
                                    self.status = "تم إلغاء إذن المجلد العام؛ سيُستخدم مجلد التطبيق للتنزيلات الجديدة.".into();
                                    self.persist();
                                }
                                Some(Ok(false)) => self.status = "تعذر إلغاء إذن المجلد من Android.".into(),
                                Some(Err(error)) => self.status = format!("تعذر إلغاء إذن المجلد: {error}"),
                                None => self.status = "خدمة Android غير متاحة.".into(),
                            }
                        }
                    } else {
                        ui.label(ar("الحفظ في مجلد التطبيق الخاص حاليًا."));
                    }
                    #[cfg(not(target_os = "android"))]
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(egui::RichText::new(self.download_dir.display().to_string())
                            .small().color(egui::Color32::from_rgb(148, 163, 184))).wrap());
                    });
                });
                }
                if self.active_tab == AppTab::Downloads {
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button(ar("استئناف المنتظر")).clicked() {
                        let ids: Vec<u64> = self.queue.entries.iter()
                            .filter(|entry| entry.state == JobState::Queued || entry.state == JobState::Failed)
                            .map(|entry| entry.id).collect();
                        for id in ids { self.start(id); }
                    }
                    if ui.button(ar("إزالة المكتمل من القائمة")).clicked() {
                        self.queue.entries.retain(|entry| entry.state != JobState::Completed);
                        self.persist();
                    }
                });
                ui.label(egui::RichText::new(ar("إزالة العنصر لا تحذف الملف الذي سبق تنزيله.")).small()
                    .color(egui::Color32::from_rgb(148, 163, 184)));
                let entries = self.queue.entries.clone();
                let active_count = entries.iter().filter(|entry| matches!(&entry.state, JobState::Queued | JobState::Downloading)).count();
                let completed_count = entries.iter().filter(|entry| entry.state == JobState::Completed).count();
                let failed_count = entries.iter().filter(|entry| entry.state == JobState::Failed).count();
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(&mut self.download_filter, DownloadFilter::All, ar(&format!("الكل ({})", entries.len())));
                    ui.selectable_value(&mut self.download_filter, DownloadFilter::Active, ar(&format!("النشطة ({active_count})")));
                    ui.selectable_value(&mut self.download_filter, DownloadFilter::Completed, ar(&format!("المكتملة ({completed_count})")));
                    ui.selectable_value(&mut self.download_filter, DownloadFilter::Failed, ar(&format!("الفاشلة ({failed_count})")));
                });
                ui.add(egui::TextEdit::singleline(&mut self.download_query)
                    .hint_text(ar("ابحث بالاسم أو الرابط…"))
                    .desired_width((width - 24.0).max(120.0)));
                let query = self.download_query.trim().to_lowercase();
                let visible: Vec<_> = entries.iter().filter(|entry| {
                    let in_state = match self.download_filter {
                        DownloadFilter::All => true,
                        DownloadFilter::Active => matches!(&entry.state, JobState::Queued | JobState::Downloading),
                        DownloadFilter::Completed => entry.state == JobState::Completed,
                        DownloadFilter::Failed => entry.state == JobState::Failed,
                    };
                    let in_search = query.is_empty()
                        || entry.filename.to_lowercase().contains(&query)
                        || entry.url.to_lowercase().contains(&query);
                    in_state && in_search
                }).collect();
                ui.horizontal_wrapped(|ui| {
                    ui.heading(ar("قائمة التنزيلات"));
                    ui.label(egui::RichText::new(ar(&format!("{} من {}", visible.len(), entries.len())))
                        .color(egui::Color32::from_rgb(148, 163, 184)));
                });
                if visible.is_empty() {
                    let empty_message = if entries.is_empty() { "لا توجد تنزيلات بعد" } else { "لا توجد عناصر في هذا التصنيف" };
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(width - 16.0);
                        ui.vertical_centered(|ui| {
                            ui.add_space(15.0);
                            ui.label(egui::RichText::new("↓").size(32.0)
                                .color(egui::Color32::from_rgb(45, 212, 191)));
                            ui.label(egui::RichText::new(ar(empty_message)).size(17.0).strong());
                            if entries.is_empty() { ui.label(ar("أضف رابطًا من قسم الرئيسية للبدء")); }
                            ui.add_space(15.0);
                        });
                    });
                }
                for entry in visible {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(width - 16.0);
                        ui.label(egui::RichText::new(ar(&entry.filename)).strong());
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(egui::Label::new(egui::RichText::new(&entry.url).small()).wrap());
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label(match &entry.state {
                                JobState::Queued => ar("بالانتظار"),
                                JobState::Downloading => ar("جارٍ التنزيل"),
                                JobState::Completed => ar("مكتمل"),
                                JobState::Failed => ar("فشل"),
                            });
                            match &entry.state {
                                JobState::Downloading => {
                                    if !entry.filename.to_ascii_lowercase().contains(".m3u8")
                                        && ui.button(ar("إيقاف مؤقت")).clicked()
                                    { self.pause_download(entry.id); }
                                    if ui.button(ar("إلغاء")).clicked() { self.cancel_download(entry.id); }
                                }
                                JobState::Queued | JobState::Failed => {
                                    let label = if entry.state == JobState::Failed { "إعادة المحاولة" } else { "تنزيل" };
                                    if ui.button(ar(label)).clicked() { self.start(entry.id); }
                                }
                                JobState::Completed => {}
                            }
                            if entry.state != JobState::Downloading && ui.button(ar("إزالة من القائمة")).clicked() {
                                if entry.state == JobState::Completed {
                                    let _ = self.queue.remove(entry.id);
                                    self.persist();
                                } else {
                                    self.cancel_download(entry.id);
                                }
                            }
                        });
                        if entry.state == JobState::Downloading {
                            let fraction = entry.total_bytes.filter(|size| *size > 0)
                                .map(|size| (entry.received_bytes as f32 / size as f32).clamp(0.0, 1.0));
                            ui.add(egui::ProgressBar::new(fraction.unwrap_or(0.0))
                                .animate(fraction.is_none())
                                .text(match entry.total_bytes {
                                    Some(total) => format!("{} / {}", format_bytes(entry.received_bytes), format_bytes(total)),
                                    None => format!("تم تنزيل {}", format_bytes(entry.received_bytes)),
                                }));
                            if let Some(speed) = self.speeds.get(&entry.id).copied().filter(|speed| *speed > 0) {
                                let mut details = format!("السرعة: {}/ث", format_bytes(speed));
                                if let Some(total) = entry.total_bytes {
                                    let remaining = total.saturating_sub(entry.received_bytes) / speed;
                                    details.push_str(&format!(" · المتبقي تقريبًا {}", format_duration(remaining)));
                                }
                                ui.label(egui::RichText::new(ar(&details)).small()
                                    .color(egui::Color32::from_rgb(148, 163, 184)));
                            }
                        } else if entry.state == JobState::Completed {
                            ui.label(ar(&format!("الحجم: {}", format_bytes(entry.received_bytes))));
                        }
                        if let Some(error) = &entry.error {
                            ui.colored_label(egui::Color32::LIGHT_RED, error);
                        }
                    });
                    ui.add_space(5.0);
                }
                }
                if !self.status.is_empty() {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(width - 16.0);
                        ui.label(ar(&self.status));
                    });
                }
            });
        });
    }
}

fn remove_partial_download(destination: &std::path::Path) -> std::io::Result<()> {
    let mut candidates = vec![destination.to_path_buf()];
    if destination.extension().and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("ts"))
    {
        candidates.push(destination.with_extension("mp4"));
    }
    for path in candidates {
        let mut partial_name = path.as_os_str().to_os_string();
        partial_name.push(".part");
        match std::fs::remove_file(PathBuf::from(partial_name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn format_duration(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    if hours > 0 { format!("{hours} س {minutes} د") }
    else if minutes > 0 { format!("{minutes} د {seconds} ث") }
    else { format!("{seconds} ث") }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

fn disambiguated_name(filename: &str, id: u64) -> String {
    let path = std::path::Path::new(filename);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("download");
    match path.extension().and_then(|s| s.to_str()) {
        Some(extension) => format!("{stem} ({id}).{extension}"),
        None => format!("{stem} ({id})"),
    }
}

async fn unique_destination(directory: &std::path::Path, filename: &str) -> PathBuf {
    let requested = directory.join(filename);
    if tokio::fs::metadata(&requested).await.is_err() { return requested; }
    let path = std::path::Path::new(filename);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("download");
    let extension = path.extension().and_then(|s| s.to_str());
    for index in 1..=9999 {
        let candidate = match extension {
            Some(ext) => directory.join(format!("{stem} ({index}).{ext}")),
            None => directory.join(format!("{stem} ({index})")),
        };
        if tokio::fs::metadata(&candidate).await.is_err() { return candidate; }
    }
    directory.join(format!("{filename}.{}", std::process::id()))
}

#[cfg(target_os = "android")]
fn open_android_directory_picker(
    app: &winit::platform::android::activity::AndroidApp,
) -> Result<(), String> {
    use jni::{objects::{JObject, JValue}, JavaVM};
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.map_err(|e| e.to_string())?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    let global = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
    let activity_result = env.new_local_ref(&global);
    std::mem::forget(global);
    let activity = activity_result.map_err(|e| e.to_string())?;
    env.call_method(&activity, "openDirectoryPicker", "()V", &[])
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(target_os = "android")]
fn android_wifi_connected(
    app: &winit::platform::android::activity::AndroidApp,
) -> Result<bool, String> {
    use jni::{objects::JObject, JavaVM};
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.map_err(|e| e.to_string())?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    let global = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
    let activity_result = env.new_local_ref(&global);
    std::mem::forget(global);
    let activity = activity_result.map_err(|e| e.to_string())?;
    env.call_method(&activity, "isWifiConnected", "()Z", &[])
        .map_err(|e| e.to_string())?.z().map_err(|e| e.to_string())
}

#[cfg(target_os = "android")]
fn release_android_directory_permission(
    app: &winit::platform::android::activity::AndroidApp,
    tree_uri: &str,
) -> Result<bool, String> {
    use jni::{objects::{JObject, JValue}, JavaVM};
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.map_err(|e| e.to_string())?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    let global = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
    let activity_result = env.new_local_ref(&global);
    std::mem::forget(global);
    let activity = activity_result.map_err(|e| e.to_string())?;
    let tree = env.new_string(tree_uri).map_err(|e| e.to_string())?;
    env.call_method(&activity, "releaseDirectoryPermission", "(Ljava/lang/String;)Z",
        &[JValue::Object(&tree)])
        .map_err(|e| e.to_string())?.z().map_err(|e| e.to_string())
}

#[cfg(target_os = "android")]
fn copy_android_file_to_tree(
    app: &winit::platform::android::activity::AndroidApp,
    tree_uri: &str,
    source: &std::path::Path,
    filename: &str,
) -> Result<bool, String> {
    use jni::{objects::{JObject, JValue}, JavaVM};
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.map_err(|e| e.to_string())?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    let global = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
    let activity_result = env.new_local_ref(&global);
    std::mem::forget(global);
    let activity = activity_result.map_err(|e| e.to_string())?;
    let tree = env.new_string(tree_uri).map_err(|e| e.to_string())?;
    let path = env.new_string(source.to_string_lossy().as_ref()).map_err(|e| e.to_string())?;
    let name = env.new_string(filename).map_err(|e| e.to_string())?;
    env.call_method(&activity, "copyFileToTree",
        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Z",
        &[JValue::Object(&tree), JValue::Object(&path), JValue::Object(&name)])
        .map_err(|e| e.to_string())?.z().map_err(|e| e.to_string())
}

#[cfg(target_os = "android")]
fn read_android_clipboard(
    app: &winit::platform::android::activity::AndroidApp,
) -> Result<Option<String>, String> {
    use jni::{objects::{JObject, JString, JValue}, JavaVM};
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.map_err(|e| e.to_string())?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    let global = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
    let activity_result = env.new_local_ref(&global);
    // AndroidApp owns this global reference; prevent JObject from deleting it.
    std::mem::forget(global);
    let activity = activity_result.map_err(|e| e.to_string())?;
    let service_name = env.new_string("clipboard").map_err(|e| e.to_string())?;
    let service = env.call_method(&activity, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;",
        &[JValue::Object(&service_name)]).map_err(|e| e.to_string())?.l().map_err(|e| e.to_string())?;
    let clip = env.call_method(&service, "getPrimaryClip", "()Landroid/content/ClipData;", &[])
        .map_err(|e| e.to_string())?.l().map_err(|e| e.to_string())?;
    if clip.is_null() { return Ok(None); }
    let item = env.call_method(&clip, "getItemAt", "(I)Landroid/content/ClipData$Item;", &[JValue::Int(0)])
        .map_err(|e| e.to_string())?.l().map_err(|e| e.to_string())?;
    let text = env.call_method(&item, "coerceToText", "(Landroid/content/Context;)Ljava/lang/CharSequence;",
        &[JValue::Object(&activity)]).map_err(|e| e.to_string())?.l().map_err(|e| e.to_string())?;
    if text.is_null() { return Ok(None); }
    let string = env.call_method(&text, "toString", "()Ljava/lang/String;", &[])
        .map_err(|e| e.to_string())?.l().map_err(|e| e.to_string())?;
    let string = JString::from(string);
    let copied: String = env.get_string(&string).map_err(|e| e.to_string())?.into();
    Ok(Some(copied))
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_org_anythinh_downloader_AnythinhActivity_nativeOnSafDirectorySelected(
    mut env: jni::JNIEnv<'_>,
    _activity: jni::objects::JObject<'_>,
    uri: jni::objects::JString<'_>,
    persisted: jni::sys::jboolean,
) {
    let uri = env.get_string(&uri).map(|value| value.into());
    if let Ok(uri) = uri {
        if let Some(callback) = SAF_CALLBACK.get() {
            if let Ok(sender) = callback.lock() {
                if let Some(sender) = sender.as_ref() {
                    let _ = sender.send((uri, persisted != 0));
                }
            }
        }
    }
}

#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: winit::platform::android::activity::AndroidApp) {
    android_logger::init_once(android_logger::Config::default().with_max_level(log::LevelFilter::Info));
    let internal = app.internal_data_path().unwrap_or_else(std::env::temp_dir);
    let downloads = app.external_data_path().unwrap_or_else(|| internal.clone()).join("Downloads");
    let app_data = internal;
    let clipboard_app = app.clone();
    let options = eframe::NativeOptions { android_app: Some(app), ..Default::default() };
    eframe::run_native("Anythinh", options, Box::new(move |cc| {
        Ok(Box::new(AnythinhApp::from_android_context(cc, app_data, downloads, clipboard_app)))
    }))
        .expect("Anythinh Android UI failed");
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn errors_are_presented_in_arabic_when_recognized() {
        assert_eq!(localized_error("HTTP 404 Not Found"), "تعذّر العثور على الملف المطلوب على الخادم.");
        assert!(localized_error("connection timed out").contains("انتهت مهلة الاتصال"));
    }
    #[test]
    fn cancellation_cleanup_removes_partials_but_preserves_completed_files() {
        let directory = tempfile::tempdir().unwrap();
        let final_file = directory.path().join("movie.mp4");
        let partial_file = directory.path().join("movie.mp4.part");
        std::fs::write(&final_file, b"complete").unwrap();
        std::fs::write(&partial_file, b"partial").unwrap();
        remove_partial_download(&final_file).unwrap();
        assert!(final_file.exists());
        assert!(!partial_file.exists());
    }

    #[test]
    fn durations_are_compact_and_readable() {
        assert_eq!(format_duration(42), "42 ث");
        assert_eq!(format_duration(125), "2 د 5 ث");
        assert_eq!(format_duration(3661), "1 س 1 د");
    }

    #[test]
    fn byte_sizes_are_formatted_human_readably() {
        assert_eq!(format_bytes(900), "900 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1_572_864), "1.5 MB");
    }

    #[test]
    fn duplicate_names_get_stable_unique_names() {
        assert_eq!(disambiguated_name("archive.tar.gz", 42), "archive.tar (42).gz");
    }
    #[tokio::test]
    async fn avoids_overwriting_existing_download() {
        let temp = tempfile::tempdir().unwrap();
        tokio::fs::write(temp.path().join("file.mp4"), b"old").await.unwrap();
        assert_eq!(unique_destination(temp.path(), "file.mp4").await.file_name().unwrap(), "file (1).mp4");
    }
}
