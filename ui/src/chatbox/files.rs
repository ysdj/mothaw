use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
#[path = "../../../src/chat_attachment.rs"]
mod limits;
use limits::{MAX_BYTES, MAX_FILES};

pub(super) struct File {
    pub name: String,
    bytes: Arc<[u8]>,
    kind: &'static str,
    texture: Option<egui::TextureHandle>,
    #[cfg(not(target_arch = "wasm32"))]
    preview: std::cell::OnceCell<tempfile::NamedTempFile>,
}
impl File {
    fn new(ctx: &egui::Context, name: String, bytes: Arc<[u8]>) -> Result<Self, String> {
        let kind = limits::kind(&bytes)
            .ok_or_else(|| format!("Unsupported file / 不支持的文件或文本超过 512 KiB · {name}"))?;
        let texture = if kind.starts_with("image/") {
            let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
                .with_guessed_format()
                .map_err(|e| e.to_string())?;
            let mut limits = image::Limits::default();
            limits.max_alloc = Some(128 * 1024 * 1024);
            limits.max_image_width = Some(16384);
            limits.max_image_height = Some(16384);
            reader.limits(limits);
            let image = reader
                .decode()
                .map_err(|e| e.to_string())?
                .thumbnail(1024, 1024)
                .into_rgba8();
            Some(ctx.load_texture(
                "chat-image",
                egui::ColorImage::from_rgba_unmultiplied(
                    [image.width() as usize, image.height() as usize],
                    image.as_raw(),
                ),
                Default::default(),
            ))
        } else {
            None
        };
        Ok(Self {
            name,
            bytes,
            kind,
            texture,
            #[cfg(not(target_arch = "wasm32"))]
            preview: Default::default(),
        })
    }
    pub fn body(&self) -> Value {
        json!({"name":self.name,"data":STANDARD.encode(&self.bytes)})
    }
    fn view(&self, ui: &mut egui::Ui, compact: bool) {
        let id = ui.id().with("preview");
        let response = if let Some(texture) = &self.texture {
            let side = if compact {
                40.
            } else {
                ui.available_width().min(320.)
            };
            ui.add(
                egui::Image::new(texture)
                    .max_size(Vec2::splat(side))
                    .corner_radius(6.)
                    .sense(egui::Sense::click()),
            )
        } else {
            let icon = if self.kind.starts_with("audio/") || self.kind.starts_with("video/") {
                &lucide::PLAY
            } else {
                &lucide::FILE_TEXT
            };
            let width = if compact {
                154.
            } else {
                ui.available_width().min(300.)
            };
            kit::navigation_item(
                ui,
                Vec2::new(width, 38.),
                icon,
                &self.name,
                false,
                kit::NavLabel::Full,
            )
        };
        kit::tooltip(
            ui,
            &response,
            &format!("{} · {} KiB", self.name, self.bytes.len().div_ceil(1024)),
        );
        if response.clicked() {
            ui.data_mut(|d| d.insert_temp(id, true));
        }
        if ui.data(|d| d.get_temp::<bool>(id) == Some(true)) {
            let modal = egui::Modal::new(id).show(ui, |ui| {
                let size = ui.ctx().content_rect().size() * 0.75;
                ui.set_width(size.x.min(740.));
                ui.horizontal(|ui| {
                    if kit::tool_button(ui, &lucide::X, "Close / 关闭", true).clicked() {
                        ui.close();
                    }
                    ui.add(egui::Label::new(&self.name).truncate());
                });
                if let Some(texture) = &self.texture {
                    ui.add(egui::Image::new(texture).max_size(size));
                } else if self.kind == "text/plain" {
                    egui::ScrollArea::vertical()
                        .max_height(size.y)
                        .show(ui, |ui| {
                            let source = std::str::from_utf8(&self.bytes).unwrap();
                            if self.name.ends_with(".md") || self.name.ends_with(".markdown") {
                                markdown(ui, source);
                            } else {
                                ui.add(
                                    egui::Label::new(RichText::new(source).monospace())
                                        .wrap()
                                        .selectable(true),
                                );
                            }
                        });
                } else {
                    ui.label(format!(
                        "{} · {} KiB",
                        self.kind,
                        self.bytes.len().div_ceil(1024)
                    ));
                    #[cfg(not(target_arch = "wasm32"))]
                    if kit::Button::secondary("Open / 打开")
                        .icon(&lucide::EXTERNAL_LINK)
                        .show(ui)
                        .clicked()
                    {
                        if let Err(e) = self.open() {
                            ui.data_mut(|d| d.insert_temp(id.with("error"), e.to_string()));
                        } else {
                            ui.close();
                        }
                    }
                    if let Some(err) = ui.data(|d| d.get_temp::<String>(id.with("error"))) {
                        kit::error_text(ui, &err);
                    }
                }
            });
            if modal.should_close() {
                ui.data_mut(|d| d.remove::<bool>(id));
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn open(&self) -> std::io::Result<()> {
        use std::io::Write;
        let suffix = match self.kind {
            "video/mp4" => ".mp4",
            "video/webm" => ".webm",
            "video/quicktime" => ".mov",
            "audio/wav" => ".wav",
            "audio/mp3" => ".mp3",
            "application/pdf" => ".pdf",
            _ => unreachable!(),
        };
        if self.preview.get().is_none() {
            let mut file = tempfile::Builder::new().suffix(suffix).tempfile()?;
            file.write_all(&self.bytes)?;
            self.preview.set(file).unwrap();
        }
        let path = self.preview.get().unwrap().path();
        #[cfg(target_os = "macos")]
        std::process::Command::new("open").arg(path).spawn()?;
        #[cfg(target_os = "windows")]
        std::process::Command::new("explorer").arg(path).spawn()?;
        #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
        std::process::Command::new("xdg-open").arg(path).spawn()?;
        Ok(())
    }
}

pub(super) fn markdown(ui: &mut egui::Ui, source: &str) {
    egui_extras::install_image_loaders(ui.ctx());
    egui_commonmark::CommonMarkViewer::new()
        .explicit_image_uri_scheme(true)
        .max_image_width(Some(ui.available_width() as usize))
        .show(ui, &mut Default::default(), source);
}

pub(super) fn sent(ui: &mut egui::Ui, files: &[File]) {
    for (i, f) in files.iter().enumerate() {
        ui.push_id(i, |ui| f.view(ui, false));
    }
}

#[derive(Default)]
pub(super) struct Tray {
    pub files: Vec<File>,
    pending: Option<std::sync::mpsc::Receiver<Result<Vec<File>, String>>>,
    error: Option<String>,
}
impl Tray {
    pub fn ready(&self) -> bool {
        !self.busy() && self.error.is_none()
    }
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn empty(&self) -> bool {
        self.files.is_empty() && !self.busy()
    }
    pub fn height(&self, gap: f32) -> f32 {
        if self.empty() && self.error.is_none() {
            0.
        } else {
            52. + gap
        }
    }
    pub fn show(&mut self, ui: &mut egui::Ui, en: bool) {
        if self.height(0.) == 0. {
            return;
        }
        ui.allocate_ui(Vec2::new(ui.available_width(), 52.), |ui| {
            ui.set_min_height(52.);
            if self.error.is_some() {
                ui.horizontal(|ui| {
                    if kit::tool_button(ui, &lucide::X, text(en, "Dismiss", "关闭"), true).clicked()
                    {
                        self.error = None;
                    }
                    if let Some(error) = &self.error {
                        ui.add(
                            egui::Label::new(RichText::new(error).color(ui.tokens().destructive))
                                .truncate(),
                        )
                        .on_hover_text(error);
                    }
                });
                return;
            }
            egui::ScrollArea::horizontal().show(ui, |ui| {
                ui.horizontal(|ui| {
                    let mut remove = None;
                    for (i, file) in self.files.iter().enumerate() {
                        ui.push_id(i, |ui| {
                            file.view(ui, true);
                            if kit::tool_button(
                                ui,
                                &lucide::X,
                                text(en, "Remove attachment", "移除附件"),
                                true,
                            )
                            .clicked()
                            {
                                remove = Some(i);
                            }
                        });
                    }
                    if let Some(i) = remove {
                        self.files.remove(i);
                    }
                    if self.busy() {
                        ui.spinner();
                    }
                });
            });
        });
    }
    pub fn receive(&mut self, ui: &mut egui::Ui, focused: bool) {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(Ok(files)) => self.files.extend(files),
                Ok(Err(error)) => self.error = Some(error),
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(_) => self.error = Some("Attachment read failed / 读取失败".into()),
            }
            self.pending = None;
        }
        let dropped = ui.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
        if !dropped.is_empty() {
            self.load(ui.ctx(), move || Ok(dropped));
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if focused
            && ui.input(|i| {
                i.events.iter().any(|e| {
                    matches!(
                        e,
                        egui::Event::Paste(_)
                            | egui::Event::Key {
                                key: egui::Key::V,
                                pressed: false,
                                modifiers: egui::Modifiers { command: true, .. },
                                ..
                            }
                    )
                })
            })
        {
            let paste = ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))));
            if let Ok(mut cb) = arboard::Clipboard::new() {
                if let Ok(paths) = cb.get().file_list()
                    && !paths.is_empty()
                {
                    if !paste && cb.get_text().is_ok() {
                        return;
                    }
                    ui.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Paste(_))));
                    self.load(ui.ctx(), move || Ok(paths_to_files(paths)));
                } else if !paste
                    && cb.get_text().is_err()
                    && let Ok(image) = cb.get_image()
                {
                    self.load(ui.ctx(), move || {
                        use image::ImageEncoder;
                        let mut buf = Vec::new();
                        image::codecs::png::PngEncoder::new(&mut buf)
                            .write_image(
                                &image.bytes,
                                image.width as u32,
                                image.height as u32,
                                image::ExtendedColorType::Rgba8,
                            )
                            .map_err(|e| e.to_string())?;
                        Ok(vec![egui::DroppedFile {
                            name: "Clipboard.png".into(),
                            bytes: Some(buf.into()),
                            ..Default::default()
                        }])
                    });
                }
            }
        }
    }
    pub fn pick(&mut self, ui: &mut egui::Ui, en: bool) {
        let button = if crate::mobile::active(ui.ctx()) {
            kit::touch_tool
        } else {
            kit::tool_button
        };
        if button(
            ui,
            &lucide::PLUS,
            text(en, "Attach files", "添加附件"),
            !self.busy(),
        )
        .clicked()
        {
            #[cfg(not(target_arch = "wasm32"))]
            self.load(ui.ctx(), || {
                Ok(paths_to_files(
                    rfd::FileDialog::new().pick_files().unwrap_or_default(),
                ))
            });
            #[cfg(target_arch = "wasm32")]
            {
                let (tx, rx) = std::sync::mpsc::channel();
                self.pending = Some(rx);
                let ctx = ui.ctx().clone();
                let count = self.files.len();
                let used = self.used();
                wasm_bindgen_futures::spawn_local(async move {
                    let mut dropped = Vec::new();
                    let mut size = used;
                    for file in rfd::AsyncFileDialog::new()
                        .pick_files()
                        .await
                        .unwrap_or_default()
                    {
                        let data = file.read().await;
                        size += data.len();
                        dropped.push(egui::DroppedFile {
                            name: file.file_name(),
                            bytes: Some(data.into()),
                            ..Default::default()
                        });
                        if size > MAX_BYTES || dropped.len() + count > MAX_FILES {
                            break;
                        }
                    }
                    let _ = tx.send(read(&ctx, dropped, count, used));
                    ctx.request_repaint();
                });
            }
        }
    }
    fn used(&self) -> usize {
        self.files.iter().map(|f| f.bytes.len()).sum()
    }
    fn load(
        &mut self,
        ctx: &egui::Context,
        source: impl FnOnce() -> Result<Vec<egui::DroppedFile>, String> + Send + 'static,
    ) {
        self.error = None;
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending = Some(rx);
        let ctx = ctx.clone();
        let count = self.files.len();
        let used = self.used();
        let run = move || {
            let _ = tx.send(source().and_then(|files| read(&ctx, files, count, used)));
            ctx.request_repaint();
        };
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(run);
        #[cfg(target_arch = "wasm32")]
        run();
    }
}
#[cfg(not(target_arch = "wasm32"))]
fn paths_to_files(paths: Vec<std::path::PathBuf>) -> Vec<egui::DroppedFile> {
    paths
        .into_iter()
        .map(|path| egui::DroppedFile {
            path: Some(path),
            ..Default::default()
        })
        .collect()
}
pub(super) fn read(
    ctx: &egui::Context,
    files: Vec<egui::DroppedFile>,
    count: usize,
    mut used: usize,
) -> Result<Vec<File>, String> {
    const LIMIT: &str = "8 files · 8 MiB / 最多 8 个附件，合计 8 MiB";
    if count + files.len() > MAX_FILES {
        return Err(LIMIT.into());
    }
    let mut out = Vec::new();
    for file in files {
        let (name, bytes) = if let Some(bytes) = file.bytes {
            (file.name, bytes)
        } else if let Some(path) = file.path {
            use std::io::Read;
            let name = path
                .file_name()
                .ok_or("Invalid filename")?
                .to_string_lossy()
                .into_owned();
            let meta = path.metadata().map_err(|e| e.to_string())?;
            if !meta.is_file() {
                return Err("Choose a file / 请选择文件".into());
            }
            if meta.len() > (MAX_BYTES - used) as u64 {
                return Err(LIMIT.into());
            }
            let mut buf = Vec::new();
            std::fs::File::open(path)
                .and_then(|f| f.take((MAX_BYTES - used + 1) as u64).read_to_end(&mut buf))
                .map_err(|e| e.to_string())?;
            (name, buf.into())
        } else {
            return Err("Missing file data".into());
        };
        used += bytes.len();
        if used > MAX_BYTES {
            return Err(LIMIT.into());
        }
        out.push(File::new(ctx, name, bytes)?);
    }
    Ok(out)
}
