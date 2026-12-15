//! Fogbreak Solid Studio browser runner: multi-mount `MountHandle` + `SliceApp` sharing `SolveApp`.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

#[cfg(target_arch = "wasm32")]
mod host_bridge;
#[cfg(target_arch = "wasm32")]
mod mouse_buttons;
#[cfg(target_arch = "wasm32")]
mod theme;
#[cfg(target_arch = "wasm32")]
mod wheel_samples;

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn mount_canvas(canvas: web_sys::HtmlCanvasElement, opts: wasm_bindgen::JsValue) -> js_sys::Promise {
    web::mount_canvas(canvas, opts)
}

#[cfg(target_arch = "wasm32")]
mod web {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::OnceLock;
    use std::sync::mpsc::{Receiver, Sender, TryRecvError};

    use fogbreak_craft_mount::{
        HitTestBox, HitTestResult, MountLifecycleState, MountOptions, PanelSlice, ReadbackVerifiedReceipt, SliceApp,
    };
    use fogbreak_craft_theme::FONT_FAMILY_SANS;
    use js_sys::{Object, Promise, Reflect};
    use serde_json::{Value, json};
    use solidcraft_control::ControlRequest;
    use solidcraft_doc::Document;
    use solidcraft_engine::Session;
    use solidcraft_engine::io::vfs;
    use solidcraft_ui_egui::{Services, SolveApp, control, documents, gpu, prefs, toolbar, viewport, window_chrome};
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::JsValue;
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen_futures::future_to_promise;

    use crate::host_bridge::{self, CommandQueue, HostCommand, LOADING_ID, SliceSlot};
    use crate::theme;

    const DEPTH_BITS: u8 = 32;

    static KERNEL_INIT: OnceLock<()> = OnceLock::new();

    thread_local! {
        static SHARED_APP: RefCell<Option<Rc<RefCell<SharedSolid>>>> = const { RefCell::new(None) };
    }

    struct PendingControl {
        reply: Receiver<Value>,
        tx: Sender<Result<Value, String>>,
    }

    #[derive(Clone, Debug)]
    struct PrinterBedOverlay {
        width_mm: f64,
        depth_mm: f64,
        height_mm: f64,
        label: Option<String>,
        fits: bool,
    }

    #[derive(Clone, Debug)]
    struct ToolpathSegmentOverlay {
        from: [f64; 3],
        to: [f64; 3],
        layer_index: usize,
        color: egui::Color32,
    }

    #[derive(Clone, Debug)]
    struct ToolpathOverlay {
        enabled: bool,
        max_layer: usize,
        segments: Vec<ToolpathSegmentOverlay>,
    }

    const MAX_TOOLPATH_OVERLAY_SEGMENTS: usize = 250_000;

    fn parse_vec3(val: Option<&Value>) -> Option<[f64; 3]> {
        let arr = val?.as_array()?;
        if arr.len() < 3 {
            return None;
        }
        let x = arr.first()?.as_f64()?;
        let y = arr.get(1)?.as_f64()?;
        let z = arr.get(2)?.as_f64()?;
        if x.is_finite() && y.is_finite() && z.is_finite() {
            Some([x, y, z])
        } else {
            None
        }
    }

    fn parse_hex_color(raw: Option<&str>) -> egui::Color32 {
        let Some(s) = raw.map(str::trim) else {
            return egui::Color32::from_rgb(56, 189, 248);
        };
        let hex = s.strip_prefix('#').unwrap_or(s);
        if hex.len() == 6
            && let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..2], 16),
                u8::from_str_radix(&hex[2..4], 16),
                u8::from_str_radix(&hex[4..6], 16),
            )
        {
            return egui::Color32::from_rgb(r, g, b);
        }
        egui::Color32::from_rgb(56, 189, 248)
    }

    fn draw_fdm_overlays(shared: &SharedSolid, ui: &egui::Ui) {
        if shared.printer_bed.is_none() && shared.toolpath_preview.is_none() {
            return;
        }
        let Some(vp_rect) = shared.app.viewport.rect else {
            return;
        };
        if vp_rect.width() <= 1.0 || vp_rect.height() <= 1.0 {
            return;
        }
        let proj = viewport::projection(&shared.app, vp_rect);
        let painter = ui.painter_at(vp_rect);
        let to_pt = |p: [f64; 3]| -> Option<egui::Pos2> {
            let m = &proj.vp.0;
            let cx = m[0][0] * p[0] + m[1][0] * p[1] + m[2][0] * p[2] + m[3][0];
            let cy = m[0][1] * p[0] + m[1][1] * p[1] + m[2][1] * p[2] + m[3][1];
            let cw = m[0][3] * p[0] + m[1][3] * p[1] + m[2][3] * p[2] + m[3][3];
            if cw <= 1e-9 {
                return None;
            }
            let nx = cx / cw;
            let ny = cy / cw;
            Some(egui::pos2(
                proj.rect.left() + ((nx + 1.0) * 0.5 * proj.rect.width() as f64) as f32,
                proj.rect.top() + ((1.0 - ny) * 0.5 * proj.rect.height() as f64) as f32,
            ))
        };

        if let Some(bed) = &shared.printer_bed {
            let hx = bed.width_mm * 0.5;
            let hy = bed.depth_mm * 0.5;
            let hz = bed.height_mm;
            let base_color = if bed.fits {
                egui::Color32::from_rgba_unmultiplied(45, 212, 191, 210)
            } else {
                egui::Color32::from_rgba_unmultiplied(244, 63, 94, 230)
            };
            let cage_color = if bed.fits {
                egui::Color32::from_rgba_unmultiplied(56, 189, 248, 95)
            } else {
                egui::Color32::from_rgba_unmultiplied(244, 63, 94, 130)
            };
            let b = [
                [-hx, -hy, 0.0],
                [hx, -hy, 0.0],
                [hx, hy, 0.0],
                [-hx, hy, 0.0],
            ];
            let t = [
                [-hx, -hy, hz],
                [hx, -hy, hz],
                [hx, hy, hz],
                [-hx, hy, hz],
            ];
            for i in 0..4 {
                let next = (i + 1) % 4;
                if let (Some(p0), Some(p1)) = (to_pt(b[i]), to_pt(b[next])) {
                    painter.line_segment([p0, p1], egui::Stroke::new(1.5, base_color));
                }
                if let (Some(p0), Some(p1)) = (to_pt(t[i]), to_pt(t[next])) {
                    painter.line_segment([p0, p1], egui::Stroke::new(1.0, cage_color));
                }
                if let (Some(p0), Some(p1)) = (to_pt(b[i]), to_pt(t[i])) {
                    painter.line_segment([p0, p1], egui::Stroke::new(1.0, cage_color));
                }
            }
            if hx > 2.0 && hy > 2.0 {
                let mx = hx - 1.0;
                let my = hy - 1.0;
                let m = [
                    [-mx, -my, 0.0],
                    [mx, -my, 0.0],
                    [mx, my, 0.0],
                    [-mx, my, 0.0],
                ];
                let margin_color = egui::Color32::from_rgba_unmultiplied(251, 191, 36, 110);
                for i in 0..4 {
                    let next = (i + 1) % 4;
                    if let (Some(p0), Some(p1)) = (to_pt(m[i]), to_pt(m[next])) {
                        painter.line_segment([p0, p1], egui::Stroke::new(1.0, margin_color));
                    }
                }
            }
            if let Some(label) = &bed.label
                && let Some(anchor) = to_pt([-hx, -hy, 0.0])
            {
                let status_txt = if bed.fits { "FITS" } else { "EXCEEDS BED" };
                painter.text(
                    anchor + egui::vec2(6.0, -6.0),
                    egui::Align2::LEFT_BOTTOM,
                    format!("{label} ({status_txt})"),
                    egui::FontId::proportional(11.0),
                    base_color,
                );
            }
        }

        if let Some(tp) = &shared.toolpath_preview
            && tp.enabled
        {
            for seg in &tp.segments {
                if seg.layer_index > tp.max_layer {
                    continue;
                }
                if let (Some(p0), Some(p1)) = (to_pt(seg.from), to_pt(seg.to)) {
                    let is_active_layer = seg.layer_index == tp.max_layer;
                    let width = if is_active_layer { 1.8 } else { 1.0 };
                    painter.line_segment([p0, p1], egui::Stroke::new(width, seg.color));
                }
            }
        }
    }

    pub struct SharedSolid {
        app: SolveApp,
        queue: CommandQueue,
        control_tx: Sender<ControlRequest>,
        pending_controls: Vec<PendingControl>,
        wheel_gestures: solidcraft_ui_egui::WebWheelGestures,
        wheel_samples: Rc<RefCell<Vec<solidcraft_ui_egui::wheel_hint::WheelSample>>>,
        mouse_buttons: Rc<RefCell<crate::mouse_buttons::Tracker>>,
        dark: bool,
        applied_dark: Option<bool>,
        revision: u64,
        ready_emitted: bool,
        printer_bed: Option<PrinterBedOverlay>,
        toolpath_preview: Option<ToolpathOverlay>,
    }

    impl SharedSolid {
        fn set_theme(&mut self, dark: bool) {
            self.dark = dark;
            self.applied_dark = None;
            let target = if dark { "dark" } else { "light" };
            self.app.preferences.theme = target.to_string();
            solidcraft_theme::set_dark(dark);
        }

        fn process_host_commands(&mut self) {
            for cmd in self.queue.drain() {
                match cmd {
                    HostCommand::OpenBytes { name, bytes } => {
                        let clean = name.trim().trim_start_matches('/').to_string();
                        let vpath = format!("/host/{clean}");
                        vfs::insert(&vpath, bytes);
                        self.app.home.open = false;
                        self.app.open_path_async(&vpath);
                    }
                    HostCommand::Screenshot { width, height, tx } => {
                        let res = control::view_png(&self.app, width as u32, height as u32);
                        let _ = tx.send(res);
                    }
                    HostCommand::Export { format, tx } => {
                        let res = self.export_bytes(&format);
                        let _ = tx.send(res);
                    }
                    HostCommand::Import { name, bytes, tx } => {
                        let res = self.import_bytes(&name, bytes);
                        let _ = tx.send(res);
                    }
                    HostCommand::SetTheme { dark } => {
                        self.set_theme(dark);
                    }
                    HostCommand::Request { method, params, tx } => {
                        self.handle_request(method, params, tx);
                    }
                }
            }
        }

        fn export_bytes(&self, format: &str) -> Result<Vec<u8>, String> {
            let fmt = format.trim().trim_start_matches('.').to_ascii_lowercase();
            let name = self.app.session.save_as_name();
            if fmt == "sc" || fmt == "design" {
                return solidcraft_io::write_design(&self.app.session.doc).map_err(|e| e.to_string());
            }
            let world = self.app.session.world_state().map_err(|e| e.to_string())?;
            if fmt == "glb" {
                return solidcraft_io::export_glb(
                    &self.app.session.doc,
                    &self.app.session.model.state(),
                    &world,
                    &[],
                    &name,
                    solidcraft_io::MeshQuality::Standard,
                )
                .map_err(|e| e.to_string());
            }
            let io_fmt = match fmt.as_str() {
                "step" | "stp" => solidcraft_io::Format::Step,
                "3mf" => solidcraft_io::Format::ThreeMf,
                "stl" => solidcraft_io::Format::StlBinary,
                "obj" => solidcraft_io::Format::Obj,
                "iges" | "igs" => solidcraft_io::Format::Iges,
                _ => return Err(format!("unsupported export format `{fmt}`")),
            };
            if io_fmt == solidcraft_io::Format::Step && !self.app.session.doc.occurrences.is_empty() {
                return solidcraft_io::step_assembly(
                    &self.app.session.doc,
                    &self.app.session.doc.painted(&self.app.session.model.state()),
                    &name,
                )
                .map_err(|e| e.to_string());
            }
            let painted = self.app.session.doc.painted(&world);
            solidcraft_io::export_with_metadata(&painted, &[], io_fmt, &name, &self.app.session.doc.metadata)
                .map_err(|e| e.to_string())
        }

        fn import_bytes(&mut self, name: &str, bytes: Vec<u8>) -> Result<Value, String> {
            let byte_len = bytes.len();
            let clean = name.trim().trim_start_matches('/').to_string();
            let vpath = format!("/import/{clean}");
            vfs::insert(&vpath, bytes);
            self.app.home.open = false;
            if solidcraft_io::is_design_path(&clean) {
                self.app.open_path_async(&vpath);
                return Ok(json!({ "ok": true, "name": clean, "byteLength": byte_len }));
            }
            self.app.insert_path_async(&vpath);
            Ok(json!({ "ok": true, "name": clean, "byteLength": byte_len }))
        }

        fn dispatch_control(&mut self, method: &str, params: Value, tx: Sender<Result<Value, String>>) {
            let (req, reply) = ControlRequest::new(method, params);
            if self.control_tx.send(req).is_err() {
                let _ = tx.send(Err("Fogbreak Solid control queue closed".to_string()));
                return;
            }
            self.pending_controls.push(PendingControl { reply, tx });
        }

        fn handle_request(&mut self, method: String, params: Value, tx: Sender<Result<Value, String>>) {
            match method.as_str() {
                "__ui_inspect" | "ui.inspect" => {
                    let status = self.app.status.as_ref().map(|(s, _, _)| s.clone()).unwrap_or_default();
                    let _ = tx.send(Ok(json!({
                        "engineId": host_bridge::ENGINE_ID,
                        "hostMode": "page",
                        "theme": self.app.preferences.theme,
                        "gpu": self.app.viewport.gpu.is_some(),
                        "status": status,
                        "dirty": documents::any_dirty(&self.app),
                        "tab": self.app.ui.tab,
                        "designShown": toolbar::design_shown(&self.app),
                        "commandsCount": solidcraft_engine::cmd::command_specs().len(),
                        "activeMounts": host_bridge::active_mount_count(),
                    })));
                }
                "commands" | "listCommands" | "engine.commands" => {
                    let _ = tx.send(Ok(host_bridge::all_commands_json()));
                }
                "command.describe" | "describeCommand" => {
                    let id = params.get("id").or_else(|| params.get("command")).and_then(Value::as_str).unwrap_or("");
                    let _ = tx.send(Ok(host_bridge::describe_command_json(id)));
                }
                "io.formats" => {
                    let _ = tx.send(Ok(host_bridge::io_formats_json()));
                }
                "io.export" => {
                    let format = params
                        .get("format")
                        .and_then(Value::as_str)
                        .unwrap_or("step")
                        .trim_start_matches('.')
                        .to_ascii_lowercase();
                    match self.export_bytes(&format) {
                        Ok(bytes) => {
                            let stem = self.app.session.save_as_name();
                            let filename = format!("{stem}.{format}");
                            let encoded = host_bridge::base64_encode(&bytes);
                            let _ = tx.send(Ok(json!({
                                "ok": true,
                                "filename": filename,
                                "format": format,
                                "mimeType": host_bridge::mime_for_solid_ext(&format),
                                "byteLength": bytes.len(),
                                "data": encoded,
                            })));
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                        }
                    }
                }
                "io.import" => match host_bridge::extract_import_from_json(&params) {
                    Ok((name, bytes)) => {
                        let res = self.import_bytes(&name, bytes);
                        let _ = tx.send(res);
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                    }
                },
                "selection.hitTest" => {
                    let slice = params
                        .get("panelSlice")
                        .or_else(|| params.get("panel_slice"))
                        .and_then(Value::as_str)
                        .and_then(PanelSlice::parse)
                        .unwrap_or(PanelSlice::Viewport);
                    let handle_id = params.get("handleId").and_then(Value::as_str).unwrap_or("");
                    let imap = host_bridge::viewport_input_map(handle_id);
                    let hb = host_bridge::parse_hit_test_box(&params, imap.as_ref(), slice);
                    let res = host_bridge::hit_test_solid(&self.app.session, slice, &hb);
                    let _ = tx.send(serde_json::to_value(&res).map_err(|e| e.to_string()));
                }
                "beforeStop.readbackReceipt" => {
                    let verb = params.get("verb").and_then(Value::as_str).unwrap_or("beforeStop");
                    let receipt = host_bridge::readback_receipt_solid(&self.app.session, self.revision, verb);
                    let _ = tx.send(serde_json::to_value(&receipt).map_err(|e| e.to_string()));
                }
                "theme.set" => {
                    let dark = params
                        .get("dark")
                        .and_then(Value::as_bool)
                        .or_else(|| {
                            params
                                .get("theme")
                                .or_else(|| params.get("mode"))
                                .and_then(Value::as_str)
                                .map(|s| !s.eq_ignore_ascii_case("light"))
                        })
                        .unwrap_or(true);
                    self.set_theme(dark);
                    let _ = tx.send(Ok(json!({ "theme": if dark { "dark" } else { "light" } })));
                }
                "file.saveDesign" => match solidcraft_io::write_design(&self.app.session.doc).map_err(|e| e.to_string()) {
                    Ok(bytes) => {
                        let name = format!("{}.sc", self.app.session.save_as_name());
                        host_bridge::emit_save(&name, "sc", &bytes);
                        self.app.session.mark_saved();
                        let _ = tx.send(Ok(json!({ "name": name, "byteLength": bytes.len() })));
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err));
                    }
                },
                "solid.setPrinterBed" => {
                    if params.get("clear").and_then(Value::as_bool) == Some(true) {
                        self.printer_bed = None;
                        let _ = tx.send(Ok(json!({ "ok": true, "command": "solid.setPrinterBed", "cleared": true })));
                        return;
                    }
                    let width_mm = params
                        .get("widthMm")
                        .or_else(|| params.get("width_mm"))
                        .or_else(|| params.get("length"))
                        .and_then(Value::as_f64);
                    let depth_mm = params
                        .get("depthMm")
                        .or_else(|| params.get("depth_mm"))
                        .or_else(|| params.get("width"))
                        .and_then(Value::as_f64);
                    let height_mm = params
                        .get("heightMm")
                        .or_else(|| params.get("height_mm"))
                        .or_else(|| params.get("height"))
                        .and_then(Value::as_f64);
                    let (Some(w), Some(d), Some(h)) = (width_mm, depth_mm, height_mm) else {
                        let _ = tx.send(Err("solid.setPrinterBed requires positive widthMm, depthMm, and heightMm".to_string()));
                        return;
                    };
                    if !(w.is_finite() && d.is_finite() && h.is_finite() && w > 0.0 && d > 0.0 && h > 0.0) {
                        let _ = tx.send(Err("solid.setPrinterBed dimensions must be positive finite numbers".to_string()));
                        return;
                    }
                    let label = params.get("label").and_then(Value::as_str).map(str::to_string);
                    let fits = params.get("fits").and_then(Value::as_bool).unwrap_or(true);
                    self.printer_bed = Some(PrinterBedOverlay {
                        width_mm: w,
                        depth_mm: d,
                        height_mm: h,
                        label: label.clone(),
                        fits,
                    });
                    let _ = tx.send(Ok(json!({
                        "ok": true,
                        "command": "solid.setPrinterBed",
                        "widthMm": w,
                        "depthMm": d,
                        "heightMm": h,
                        "label": label,
                        "fits": fits,
                    })));
                }
                "toolpath.setPreview" => {
                    let raw_segments = params.get("segments").and_then(Value::as_array);
                    let enabled = params
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or_else(|| raw_segments.is_some_and(|arr| !arr.is_empty()));
                    let max_layer = params
                        .get("maxLayer")
                        .or_else(|| params.get("max_layer"))
                        .and_then(Value::as_u64)
                        .map(|v| v as usize)
                        .unwrap_or(usize::MAX);
                    if !enabled {
                        self.toolpath_preview = None;
                        let _ = tx.send(Ok(json!({
                            "ok": true,
                            "command": "toolpath.setPreview",
                            "enabled": false,
                            "segmentCount": 0,
                        })));
                        return;
                    }
                    let mut segments = Vec::new();
                    if let Some(arr) = raw_segments {
                        for item in arr.iter().take(MAX_TOOLPATH_OVERLAY_SEGMENTS) {
                            let Some(from) = parse_vec3(item.get("from")) else {
                                continue;
                            };
                            let Some(to) = parse_vec3(item.get("to")) else {
                                continue;
                            };
                            let layer_index = item
                                .get("layerIndex")
                                .or_else(|| item.get("layer_index"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0) as usize;
                            let color = parse_hex_color(
                                item.get("colorHex")
                                    .or_else(|| item.get("color_hex"))
                                    .and_then(Value::as_str),
                            );
                            segments.push(ToolpathSegmentOverlay {
                                from,
                                to,
                                layer_index,
                                color,
                            });
                        }
                    }
                    let count = segments.len();
                    self.toolpath_preview = Some(ToolpathOverlay {
                        enabled: true,
                        max_layer,
                        segments,
                    });
                    let _ = tx.send(Ok(json!({
                        "ok": true,
                        "command": "toolpath.setPreview",
                        "enabled": true,
                        "maxLayer": max_layer,
                        "segmentCount": count,
                    })));
                }
                "view.fit" => {
                    self.dispatch_control("ui.view", json!({ "view": "fit" }), tx);
                }
                "__execute_batch" => {
                    let batch = if params.is_array() { json!({ "commands": params }) } else { params };
                    self.dispatch_control("engine.batch", batch, tx);
                }
                "engine.execute"
                | "command"
                | "engine.batch"
                | "engine.script"
                | "document.inspect"
                | "doc.inspect"
                | "document.revision"
                | "document.export"
                | "document.import"
                | "document.saved"
                | "document.close" => {
                    let mapped = if method == "doc.inspect" { "document.inspect" } else { method.as_str() };
                    self.dispatch_control(mapped, params, tx);
                }
                _ if method.starts_with("ui.") || method.starts_with("control.") || method.starts_with("mcp.") => {
                    self.dispatch_control(&method, params, tx);
                }
                _ => {
                    self.dispatch_control("engine.execute", json!({ "command": method, "params": params }), tx);
                }
            }
        }

        fn poll_controls(&mut self, ctx: &egui::Context) {
            self.pending_controls.retain(|pending| match pending.reply.try_recv() {
                Ok(reply) => {
                    let res = if reply.get("ok").and_then(Value::as_bool) == Some(true) {
                        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
                    } else {
                        Err(reply
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("Fogbreak Solid request failed")
                            .to_string())
                    };
                    let _ = pending.tx.send(res);
                    false
                }
                Err(TryRecvError::Empty) => true,
                Err(TryRecvError::Disconnected) => {
                    let _ = pending.tx.send(Err("Fogbreak Solid request dropped".to_string()));
                    false
                }
            });
            if !self.pending_controls.is_empty() {
                ctx.request_repaint();
            }
        }

        fn flush_vfs_saves(&mut self) {
            for (path, bytes) in vfs::take_writes() {
                let name = path.rsplit('/').next().unwrap_or("export.bin");
                let ext = name.rsplit('.').next().unwrap_or("bin").to_ascii_lowercase();
                host_bridge::emit_save(name, &ext, &bytes);
                if path.starts_with("/downloads/") {
                    let _ = host_bridge::trigger_download(name, &bytes);
                }
            }
        }
    }

    struct SolidSliceView {
        shared: Rc<RefCell<SharedSolid>>,
        slot: Rc<RefCell<SliceSlot>>,
        handle_id: String,
    }

    impl SliceApp for SolidSliceView {
        fn engine_id(&self) -> &'static str {
            host_bridge::ENGINE_ID
        }

        fn panel_slice(&self) -> PanelSlice {
            self.slot.borrow().panel_slice
        }

        fn set_panel_slice(&mut self, slice: PanelSlice) {
            self.slot.borrow_mut().panel_slice = slice;
        }

        fn embedded_chrome(&self) -> bool {
            self.slot.borrow().embedded_chrome
        }

        fn set_embedded_chrome(&mut self, embedded: bool) {
            self.slot.borrow_mut().embedded_chrome = embedded;
        }

        fn hit_test(&self, query: &HitTestBox) -> HitTestResult {
            let shared = self.shared.borrow();
            host_bridge::hit_test_solid(&shared.app.session, self.panel_slice(), query)
        }

        fn readback_receipt(&self, verb: &str) -> ReadbackVerifiedReceipt {
            let shared = self.shared.borrow();
            host_bridge::readback_receipt_solid(&shared.app.session, shared.revision, verb)
        }
    }

    impl SolidSliceView {
        fn draw_outliner(app: &mut SolveApp, ui: &mut egui::Ui) {
            let state = app.session.model.state();
            ui.heading("Outliner");
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.label(format!("Bodies ({})", state.bodies.len()));
                for body in &state.bodies {
                    ui.label(format!("• {} (feature #{})", body.name, body.feature));
                }
                ui.add_space(6.0);
                ui.label(format!("Sketches ({})", state.sketches.len()));
                for sketch in &state.sketches {
                    let mut vis = solidcraft_ui_egui::browser::sketch_visible(app, sketch.feature);
                    if ui.checkbox(&mut vis, &sketch.name).changed() {
                        solidcraft_ui_egui::browser::set_sketch_visible(app, sketch.feature, vis);
                    }
                }
                ui.add_space(6.0);
                ui.label(format!("Features ({})", app.session.doc.features.len()));
                for feat in &app.session.doc.features {
                    let tag = if feat.suppressed { " [suppressed]" } else { "" };
                    ui.label(format!("• #{}: {}{tag}", feat.id, feat.name));
                }
            });
        }

        fn draw_inspector(app: &SolveApp, ui: &mut egui::Ui) {
            let state = app.session.model.state();
            ui.heading("Inspector");
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.label(format!("Document: {}", app.session.doc.name));
                ui.label(format!("Tab: {}", app.ui.tab));
                ui.label(format!("Dirty: {}", documents::any_dirty(app)));
                ui.label(format!("Bodies: {}", state.bodies.len()));
                ui.label(format!("Sketches: {}", state.sketches.len()));
                ui.label(format!("Features: {}", app.session.doc.features.len()));
                ui.label(format!("Selection items: {}", app.session.selection.len()));
                ui.label(format!("Theme: {}", app.preferences.theme));
            });
        }

        fn draw_layers(app: &mut SolveApp, ui: &mut egui::Ui) {
            let state = app.session.model.state();
            ui.heading("Layers & Visibility");
            ui.separator();
            ui.checkbox(&mut app.ui.show_grid, "Construction Grid");
            ui.checkbox(&mut app.ui.show_browser, "Browser Panel");
            ui.checkbox(&mut app.ui.show_timeline, "Feature Timeline");
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| {
                for sketch in &state.sketches {
                    let mut vis = solidcraft_ui_egui::browser::sketch_visible(app, sketch.feature);
                    if ui.checkbox(&mut vis, format!("Sketch: {}", sketch.name)).changed() {
                        solidcraft_ui_egui::browser::set_sketch_visible(app, sketch.feature, vis);
                    }
                }
            });
        }
    }

    impl eframe::App for SolidSliceView {
        fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            if !host_bridge::is_handle_mounted(&self.handle_id) {
                return;
            }
            let is_primary = self.panel_slice() == PanelSlice::Full || !host_bridge::has_full_mount();
            let mut shared = self.shared.borrow_mut();
            if is_primary {
                shared.process_host_commands();
                shared.app.logic(ctx);
                shared.poll_controls(ctx);
                shared.flush_vfs_saves();
                shared.revision = host_bridge::emit_dirty(documents::any_dirty(&shared.app));
                if !shared.ready_emitted {
                    shared.ready_emitted = true;
                    let mut caps: Vec<String> = solidcraft_engine::cmd::command_specs()
                        .into_iter()
                        .map(|c| c.id.to_string())
                        .collect();
                    caps.push("plugin.run".to_string());
                    caps.push("solid.setPrinterBed".to_string());
                    caps.push("toolpath.setPreview".to_string());
                    host_bridge::emit_ready(&caps);
                }
            }
            if shared.applied_dark != Some(shared.dark) {
                theme::apply_craft_theme(ctx, shared.dark);
                shared.applied_dark = Some(shared.dark);
            }
        }

        fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
            if !host_bridge::is_handle_mounted(&self.handle_id) {
                raw.events.clear();
                return;
            }
            let rect = raw.screen_rect.unwrap_or_else(|| ctx.content_rect());
            let dpr = ctx.pixels_per_point();
            host_bridge::update_viewport_input(
                &self.handle_id,
                rect.width().max(1.0),
                rect.height().max(1.0),
                dpr.max(1.0),
                raw.focused,
            );

            let slice = self.panel_slice();
            if matches!(slice, PanelSlice::Full | PanelSlice::Viewport) {
                let mut shared = self.shared.borrow_mut();
                let taps = crate::mouse_buttons::reconcile(&shared.mouse_buttons, ctx, raw);
                window_chrome::release_stale_input(ctx, raw);
                let now = raw.time.unwrap_or_else(|| ctx.input(|i| i.time));
                let browser_wheel = shared.app.preferences.browser_scroll_wheel;
                if let Some(delay) = shared.wheel_gestures.update(raw, now, browser_wheel) {
                    ctx.request_repaint_after(delay);
                }
                let samples = std::mem::take(&mut *shared.wheel_samples.borrow_mut());
                solidcraft_ui_egui::wheel_hint::feed(&mut shared.app, ctx, &samples);
                for f in std::mem::take(&mut raw.dropped_files) {
                    let name = f
                        .path()
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "dropped.sc".into());
                    let ctx_c = ctx.clone();
                    let queue_c = shared.queue.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        if let Ok(bytes) = f.bytes_async().await {
                            queue_c.push(HostCommand::OpenBytes { name, bytes });
                            ctx_c.request_repaint();
                        }
                    });
                }
                shared.app.raw_input_hook_with_taps(ctx, raw, taps);
            }
        }

        fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
            if !host_bridge::is_handle_mounted(&self.handle_id) {
                return;
            }
            let slice = self.panel_slice();
            let embedded = self.embedded_chrome();
            let mut shared = self.shared.borrow_mut();
            match slice {
                PanelSlice::Full => {
                    shared.app.embed_editor = theme::chrome_config(embedded).suppress_native_menus();
                    shared.app.ui(ui);
                    draw_fdm_overlays(&shared, ui);
                    shared.app.retain_view_pictures(frame.wgpu_render_state());
                }
                PanelSlice::Viewport => {
                    viewport::show(&mut shared.app, ui);
                    draw_fdm_overlays(&shared, ui);
                    shared.app.retain_view_pictures(frame.wgpu_render_state());
                }
                PanelSlice::Outliner => Self::draw_outliner(&mut shared.app, ui),
                PanelSlice::Inspector => Self::draw_inspector(&shared.app, ui),
                PanelSlice::Toolbar => {
                    toolbar::toolbar(&mut shared.app, ui);
                }
                PanelSlice::Layers => Self::draw_layers(&mut shared.app, ui),
                _ => {
                    shared.app.embed_editor = true;
                    shared.app.ui(ui);
                    shared.app.retain_view_pictures(frame.wgpu_render_state());
                }
            }
        }

        fn persist_egui_memory(&self) -> bool {
            false
        }
    }

    fn ensure_kernel_and_tables() {
        KERNEL_INIT.get_or_init(|| {
            solidcraft_engine::kernel::start();
            eframe::WebLogger::init(log::LevelFilter::Info).ok();
            solidcraft_ui_egui::i18n::install();
            solidcraft_look::install_tables();
            solidcraft_ui_egui::workspace::install_tabs();
            solidcraft_ui_egui::navigation_slots::install();
        });
    }

    fn query() -> String {
        web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default()
    }

    fn prefers_dark() -> bool {
        let q = query();
        if q.contains("theme=light") {
            return false;
        }
        if q.contains("theme=dark") {
            return true;
        }
        web_sys::window()
            .and_then(|w| w.match_media("(prefers-color-scheme: dark)").ok().flatten())
            .is_some_and(|m| m.matches())
    }

    fn install_viewport(app: &mut SolveApp, rs: &eframe::egui_wgpu::RenderState) {
        let backend = rs.adapter.get_info().backend;
        let depth = eframe::egui_wgpu::depth_format_from_bits(DEPTH_BITS, 0);
        let supported = eframe::egui_wgpu::supported_msaa_samples(&rs.adapter, &rs.device, rs.target_format, depth);
        let requested = gpu::scene_samples(backend, app.preferences.msaa, &supported);
        let drawn = app.set_wgpu_split(rs, DEPTH_BITS, 0, requested);
        app.msaa_supported = gpu::scene_sample_choices(backend, supported);
        log::info!("Fogbreak Solid graphics: {backend:?}, MSAA {drawn}x (saved {}x)", app.preferences.msaa);
    }

    fn get_or_create_shared_app(
        dark: bool,
        canvas: &web_sys::HtmlCanvasElement,
        window: &web_sys::Window,
        ctx: &egui::Context,
    ) -> Rc<RefCell<SharedSolid>> {
        if let Some(existing) = SHARED_APP.with(|cell| cell.borrow().clone()) {
            return existing;
        }

        let queue = CommandQueue::default();
        host_bridge::install_rpc(queue.clone(), ctx.clone());
        host_bridge::listen_host_events(canvas, queue.clone(), ctx.clone());

        let services = Services {
            pick_open: Some(Box::new(|exts: &[&str]| host_bridge::pick_upload(exts))),
            pick_save: Some(Box::new(|name: &str, _exts: &[&str]| {
                Box::pin(std::future::ready(Some(format!("/downloads/{name}"))))
            })),
            download_design: Some(Box::new(|name: &str, bytes: &[u8]| {
                host_bridge::emit_save(name, "sc", bytes);
                host_bridge::trigger_download(name, bytes)
            })),
            open_bytes: Some(Box::new(|name: &str, media_type: &str, bytes: &[u8]| {
                host_bridge::open_bytes_in_tab(name, media_type, bytes)
            })),
            run_cloud_plugin: Some(Box::new(|plugin_id: &str, entry: &str, params: &Value| {
                host_bridge::emit_plugin_run(plugin_id, entry, params)
            })),
            ..Default::default()
        };

        let (control_tx, control_rx) = std::sync::mpsc::channel();
        let mut session = Session::new(Document::new("Untitled"));
        if query().contains("sample") {
            let _ = session.run_script(&solidcraft_engine::sample::script());
            session.doc_mut().name = "Sample Plate".into();
            session.mark_saved();
        }

        let mut app = SolveApp::new(session, services).with_control(control_rx);
        app.preferences.theme = if dark { "dark" } else { "light" }.to_string();
        solidcraft_theme::set_dark(dark);
        prefs::apply_new_design(&mut app);
        app.home.open = false;

        let mouse_buttons = crate::mouse_buttons::install(window, canvas, ctx);
        let wheel_samples = crate::wheel_samples::install(window);

        let shared = Rc::new(RefCell::new(SharedSolid {
            app,
            queue,
            control_tx,
            pending_controls: Vec::new(),
            wheel_gestures: solidcraft_ui_egui::WebWheelGestures::default(),
            wheel_samples,
            mouse_buttons,
            dark,
            applied_dark: None,
            revision: 0,
            ready_emitted: false,
            printer_bed: None,
            toolpath_preview: None,
        }));
        SHARED_APP.with(|cell| *cell.borrow_mut() = Some(Rc::clone(&shared)));
        shared
    }

    async fn start_slice_runner(
        canvas: web_sys::HtmlCanvasElement,
        slot: Rc<RefCell<SliceSlot>>,
        opts: MountOptions,
    ) -> Result<(), String> {
        let existing = host_bridge::wgpu_setup_existing(&canvas, query().contains("webgl")).await?;
        let mut web_options = eframe::WebOptions {
            depth_buffer: 0,
            ..Default::default()
        };
        web_options.wgpu_options.wgpu_setup = eframe::egui_wgpu::WgpuSetup::Existing(existing);

        let runner = eframe::WebRunner::new();
        let runner_for_slot = runner.clone();
        slot.borrow_mut().runner = Some(runner_for_slot);

        let handle_id = slot.borrow().handle_id.clone();
        let slot_for_cb = Rc::clone(&slot);
        let canvas_for_cb = canvas.clone();
        runner
            .start(
                canvas,
                web_options,
                Box::new(move |cc| {
                    let Some(window) = web_sys::window() else {
                        return Err("missing browser window".into());
                    };
                    solidcraft_ui_egui::fonts::setup_fonts(&cc.egui_ctx);
                    gpu::install_cpu_picture_renderer();
                    theme::apply_craft_theme(&cc.egui_ctx, opts.dark);

                    let shared = get_or_create_shared_app(opts.dark, &canvas_for_cb, &window, &cc.egui_ctx);
                    {
                        let mut sh = shared.borrow_mut();
                        if sh.app.viewport.gpu.is_none()
                            && let Some(rs) = &cc.wgpu_render_state
                        {
                            install_viewport(&mut sh.app, rs);
                        }
                    }
                    slot_for_cb.borrow_mut().ctx = Some(cc.egui_ctx.clone());

                    if let Some(doc) = window.document()
                        && let Some(el) = doc.get_element_by_id(LOADING_ID)
                    {
                        el.remove();
                    }

                    Ok(Box::new(SolidSliceView {
                        shared,
                        slot: slot_for_cb,
                        handle_id,
                    }))
                }),
            )
            .await
            .map_err(|e| format!("{e:?}"))
    }

    fn build_mount_handle(slot: Rc<RefCell<SliceSlot>>, opts: MountOptions) -> Object {
        let handle_obj = Object::new();
        let handle_id = slot.borrow().handle_id.clone();

        let _ = Reflect::set(&handle_obj, &"handleId".into(), &JsValue::from_str(&handle_id));
        let _ = Reflect::set(&handle_obj, &"engineId".into(), &JsValue::from_str(host_bridge::ENGINE_ID));
        let _ = Reflect::set(&handle_obj, &"wgpuSetup".into(), &JsValue::from_str("existing"));
        let _ = Reflect::set(&handle_obj, &"requiresCoopCoep".into(), &JsValue::from_bool(false));
        let _ = Reflect::set(&handle_obj, &"fontSans".into(), &JsValue::from_str(FONT_FAMILY_SANS));
        host_bridge::set_handle_slice(&handle_obj, opts.panel_slice);
        host_bridge::set_handle_state(&handle_obj, MountLifecycleState::Mounted);

        // park()
        {
            let h_id = handle_id.clone();
            let h_obj = handle_obj.clone();
            let s_ref = Rc::clone(&slot);
            let f = Closure::<dyn Fn() -> Promise>::new(move || {
                let _ = host_bridge::registry_park(&h_id);
                host_bridge::set_handle_state(&h_obj, MountLifecycleState::Parked);
                if let Some(runner) = s_ref.borrow_mut().runner.take() {
                    runner.destroy();
                }
                future_to_promise(async { Ok(JsValue::UNDEFINED) })
            });
            let _ = Reflect::set(&handle_obj, &"park".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        // resume(canvas?)
        {
            let h_id = handle_id.clone();
            let h_obj = handle_obj.clone();
            let s_ref = Rc::clone(&slot);
            let base_opts = opts.clone();
            let f = Closure::<dyn Fn(JsValue) -> Promise>::new(move |maybe_canvas: JsValue| {
                let h_id = h_id.clone();
                let h_obj = h_obj.clone();
                let s_ref = Rc::clone(&s_ref);
                let mut r_opts = base_opts.clone();
                r_opts.panel_slice = s_ref.borrow().panel_slice;
                r_opts.embedded_chrome = s_ref.borrow().embedded_chrome;
                future_to_promise(async move {
                    let canvas = if !maybe_canvas.is_undefined() && !maybe_canvas.is_null() {
                        let c = maybe_canvas
                            .dyn_into::<web_sys::HtmlCanvasElement>()
                            .map_err(|_| JsValue::from_str("resume(canvas) requires an HTMLCanvasElement"))?;
                        host_bridge::check_not_iframe(Some(&c)).map_err(|e| JsValue::from_str(&e))?;
                        s_ref.borrow_mut().canvas = c.clone();
                        c
                    } else {
                        s_ref.borrow().canvas.clone()
                    };
                    host_bridge::stamp_canvas_attrs(&canvas, &h_id, &r_opts);
                    let _ = host_bridge::registry_resume(&h_id);
                    start_slice_runner(canvas, s_ref, r_opts)
                        .await
                        .map_err(|e| JsValue::from_str(&e))?;
                    host_bridge::set_handle_state(&h_obj, MountLifecycleState::Mounted);
                    Ok(JsValue::UNDEFINED)
                })
            });
            let _ = Reflect::set(&handle_obj, &"resume".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        // resize(widthPx, heightPx, devicePixelRatio?)
        {
            let h_id = handle_id.clone();
            let s_ref = Rc::clone(&slot);
            let f = Closure::<dyn Fn(f32, f32, JsValue)>::new(move |w: f32, h: f32, dpr_val: JsValue| {
                let dpr = dpr_val.as_f64().map_or(1.0, |v| v as f32).max(1.0);
                let _ = host_bridge::registry_resize(&h_id, w, h, dpr);
                let slot_b = s_ref.borrow();
                if w > 0.0 && h > 0.0 {
                    slot_b.canvas.set_width((w * dpr).round() as u32);
                    slot_b.canvas.set_height((h * dpr).round() as u32);
                }
                if let Some(ctx) = &slot_b.ctx {
                    ctx.request_repaint();
                }
            });
            let _ = Reflect::set(&handle_obj, &"resize".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        // setPanelSlice(slice)
        {
            let h_id = handle_id.clone();
            let h_obj = handle_obj.clone();
            let s_ref = Rc::clone(&slot);
            let f = Closure::<dyn Fn(String)>::new(move |slice_str: String| {
                if let Some(parsed) = PanelSlice::parse(&slice_str) {
                    let _ = host_bridge::registry_set_slice(&h_id, parsed);
                    let mut slot_b = s_ref.borrow_mut();
                    slot_b.panel_slice = parsed;
                    let _ = slot_b.canvas.set_attribute("data-panel-slice", parsed.as_str());
                    host_bridge::set_handle_slice(&h_obj, parsed);
                    if let Some(ctx) = &slot_b.ctx {
                        ctx.request_repaint();
                    }
                }
            });
            let _ = Reflect::set(&handle_obj, &"setPanelSlice".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        // execute(command, params)
        {
            let s_ref = Rc::clone(&slot);
            let f = Closure::<dyn Fn(String, JsValue) -> Promise>::new(move |cmd: String, params: JsValue| {
                let p = host_bridge::parse_params(&params);
                dispatch_via_shared(&s_ref, cmd, p)
            });
            let _ = Reflect::set(&handle_obj, &"execute".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        // rpc(method, params)
        {
            let h_id = handle_id.clone();
            let s_ref = Rc::clone(&slot);
            let f = Closure::<dyn Fn(String, JsValue) -> Promise>::new(move |method: String, params: JsValue| {
                let mut p = host_bridge::parse_params(&params);
                if let Some(obj) = p.as_object_mut() {
                    obj.entry("handleId").or_insert_with(|| Value::String(h_id.clone()));
                    if !obj.contains_key("panelSlice") && !obj.contains_key("panel_slice") {
                        obj.insert(
                            "panelSlice".to_string(),
                            Value::String(s_ref.borrow().panel_slice.as_str().to_string()),
                        );
                    }
                }
                dispatch_via_shared(&s_ref, method, p)
            });
            let _ = Reflect::set(&handle_obj, &"rpc".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        // dispose()
        {
            let h_id = handle_id;
            let h_obj = handle_obj.clone();
            let s_ref = Rc::clone(&slot);
            let f = Closure::<dyn Fn() -> Promise>::new(move || {
                let _ = host_bridge::registry_dispose(&h_id);
                host_bridge::set_handle_state(&h_obj, MountLifecycleState::Disposed);
                if let Some(runner) = s_ref.borrow_mut().runner.take() {
                    runner.destroy();
                }
                host_bridge::remove_slot(&h_id);
                future_to_promise(async { Ok(JsValue::UNDEFINED) })
            });
            let _ = Reflect::set(&handle_obj, &"dispose".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        handle_obj
    }

    fn dispatch_via_shared(slot: &Rc<RefCell<SliceSlot>>, method: String, params: Value) -> Promise {
        let Some(ctx) = slot.borrow().ctx.clone() else {
            return Promise::reject(&JsValue::from_str("MountHandle viewport context is not active"));
        };
        let Some(shared) = SHARED_APP.with(|cell| cell.borrow().clone()) else {
            return Promise::reject(&JsValue::from_str("Fogbreak Solid app is not initialized"));
        };
        let queue = shared.borrow().queue.clone();
        host_bridge::dispatch_req(queue, ctx, method, params)
    }

    pub fn mount_canvas(canvas: web_sys::HtmlCanvasElement, opts: JsValue) -> Promise {
        ensure_kernel_and_tables();
        future_to_promise(async move {
            host_bridge::check_not_iframe(Some(&canvas)).map_err(|e| JsValue::from_str(&e))?;
            let mount_opts = host_bridge::parse_mount_options(&opts, prefers_dark());
            let rec = host_bridge::register_mount(&mount_opts);
            host_bridge::stamp_canvas_attrs(&canvas, &rec.handle_id, &mount_opts);

            let slot = Rc::new(RefCell::new(SliceSlot {
                handle_id: rec.handle_id.clone(),
                panel_slice: mount_opts.panel_slice,
                embedded_chrome: mount_opts.embedded_chrome,
                canvas: canvas.clone(),
                runner: None,
                ctx: None,
            }));
            host_bridge::register_slot(Rc::clone(&slot));

            start_slice_runner(canvas, Rc::clone(&slot), mount_opts.clone())
                .await
                .map_err(|e| JsValue::from_str(&e))?;

            let handle_obj = build_mount_handle(slot, mount_opts);
            Ok(handle_obj.into())
        })
    }

    pub fn start() {
        ensure_kernel_and_tables();
        if let Some(canvas) = host_bridge::find_auto_mount_canvas() {
            let _ = mount_canvas(canvas, JsValue::UNDEFINED);
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {
    web::start();
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {}
