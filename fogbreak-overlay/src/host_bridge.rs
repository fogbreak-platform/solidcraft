//! Multi-mount `<canvas data-host="page">` bridge, `WgpuSetup::Existing` pool, and `MountHandle` RPCs.
#![cfg(target_arch = "wasm32")]
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::mpsc::{Sender, TryRecvError, channel};

use fogbreak_craft_mount::{
    HitTarget, HitTestBox, HitTestResult, MountLifecycleState, MountOptions, MountRegistry, PanelSlice,
    ReadbackVerifiedReceipt, REQUIRES_COOP_COEP, ViewportInputMap,
};
use fogbreak_craft_theme::{FONT_FAMILY_MONO, FONT_FAMILY_SANS};
use js_sys::{Array, Function, Object, Promise, Reflect, Uint8Array};
use serde_json::{Value, json};
use solidcraft_engine::io::vfs;
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::{JsFuture, future_to_promise};

pub const ENGINE_ID: &str = "fogbreak-solid";
pub const HOST_KEY: &str = "fogbreakSolidHost";
pub const CANVAS_ID: &str = "fogbreak_solid_canvas";
pub const LOADING_ID: &str = "fogbreak_solid_loading";

const EXPORT_FORMATS: [&str; 7] = ["step", "3mf", "stl", "obj", "glb", "iges", "sc"];
const IMPORT_FORMATS: [&str; 8] = ["sc", "step", "stp", "iges", "igs", "3mf", "stl", "obj"];

pub enum HostCommand {
    Request {
        method: String,
        params: Value,
        tx: Sender<Result<Value, String>>,
    },
    Screenshot {
        width: usize,
        height: usize,
        tx: Sender<Result<Vec<u8>, String>>,
    },
    Export {
        format: String,
        tx: Sender<Result<Vec<u8>, String>>,
    },
    Import {
        name: String,
        bytes: Vec<u8>,
        tx: Sender<Result<Value, String>>,
    },
    OpenBytes {
        name: String,
        bytes: Vec<u8>,
    },
    SetTheme {
        dark: bool,
    },
}

#[derive(Clone, Default)]
pub struct CommandQueue {
    items: Rc<RefCell<Vec<HostCommand>>>,
}

impl CommandQueue {
    pub fn push(&self, cmd: HostCommand) {
        self.items.borrow_mut().push(cmd);
    }

    pub fn drain(&self) -> Vec<HostCommand> {
        self.items.borrow_mut().drain(..).collect()
    }
}

pub struct SliceSlot {
    pub handle_id: String,
    pub panel_slice: PanelSlice,
    pub embedded_chrome: bool,
    pub canvas: web_sys::HtmlCanvasElement,
    pub runner: Option<eframe::WebRunner>,
    pub ctx: Option<egui::Context>,
}

thread_local! {
    static CANVAS_REF: RefCell<Option<web_sys::HtmlCanvasElement>> = const { RefCell::new(None) };
    static LAST_DIRTY: RefCell<Option<bool>> = const { RefCell::new(None) };
    static REVISION: RefCell<u64> = const { RefCell::new(0) };
    static REGISTRY: RefCell<MountRegistry> = RefCell::new(MountRegistry::default());
    static SHARED_WGPU: RefCell<Option<eframe::egui_wgpu::WgpuSetupExisting>> = const { RefCell::new(None) };
    static SLICE_SLOTS: RefCell<BTreeMap<String, Rc<RefCell<SliceSlot>>>> = RefCell::new(BTreeMap::new());
}

#[derive(Clone, Debug)]
struct WebDisplay;

impl eframe::egui_wgpu::wgpu::rwh::HasDisplayHandle for WebDisplay {
    fn display_handle(
        &self,
    ) -> Result<eframe::egui_wgpu::wgpu::rwh::DisplayHandle<'_>, eframe::egui_wgpu::wgpu::rwh::HandleError> {
        Ok(eframe::egui_wgpu::wgpu::rwh::DisplayHandle::web())
    }
}

pub async fn wgpu_setup_existing(
    canvas: &web_sys::HtmlCanvasElement,
    force_webgl: bool,
) -> Result<eframe::egui_wgpu::WgpuSetupExisting, String> {
    if let Some(existing) = SHARED_WGPU.with(|slot| slot.borrow().clone()) {
        return Ok(existing);
    }

    let backends = if force_webgl {
        eframe::wgpu::Backends::GL
    } else {
        eframe::wgpu::Backends::PRIMARY | eframe::wgpu::Backends::GL
    };
    let descriptor = eframe::wgpu::InstanceDescriptor {
        backends,
        flags: eframe::wgpu::InstanceFlags::from_build_config().with_env(),
        backend_options: eframe::wgpu::BackendOptions::from_env_or_default(),
        memory_budget_thresholds: eframe::wgpu::MemoryBudgetThresholds::default(),
        display: Some(Box::new(WebDisplay)),
    };
    let instance = eframe::wgpu::util::new_instance_with_webgpu_detection(descriptor).await;
    let surface = instance
        .create_surface(eframe::wgpu::SurfaceTarget::Canvas(canvas.clone()))
        .map_err(|e| format!("failed to create wgpu surface: {e}"))?;
    let adapter = instance
        .request_adapter(&eframe::wgpu::RequestAdapterOptions {
            power_preference: eframe::wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        })
        .await
        .map_err(|e| format!("failed to acquire wgpu adapter: {e:?}"))?;

    let base_limits = if adapter.get_info().backend == eframe::wgpu::Backend::Gl {
        eframe::wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        eframe::wgpu::Limits::default()
    };
    let required_limits = eframe::wgpu::Limits {
        max_texture_dimension_2d: adapter.limits().max_texture_dimension_2d.max(8192),
        ..base_limits
    };
    let required_features = adapter.features()
        & (eframe::wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES
            | eframe::wgpu::Features::INDIRECT_FIRST_INSTANCE);

    let (device, queue) = adapter
        .request_device(&eframe::wgpu::DeviceDescriptor {
            label: Some("fogbreak-solid-wgpu-device"),
            required_features,
            required_limits,
            ..Default::default()
        })
        .await
        .map_err(|e| format!("failed to request wgpu device: {e}"))?;

    let existing = eframe::egui_wgpu::WgpuSetupExisting {
        instance,
        adapter,
        device,
        queue,
    };
    SHARED_WGPU.with(|slot| *slot.borrow_mut() = Some(existing.clone()));
    Ok(existing)
}

pub fn register_slot(slot: Rc<RefCell<SliceSlot>>) {
    let id = slot.borrow().handle_id.clone();
    SLICE_SLOTS.with(|map| {
        map.borrow_mut().insert(id, slot);
    });
}

pub fn remove_slot(handle_id: &str) {
    SLICE_SLOTS.with(|map| {
        map.borrow_mut().remove(handle_id);
    });
}

pub fn register_mount(opts: &MountOptions) -> fogbreak_craft_mount::MountHandleRecord {
    REGISTRY.with(|reg| reg.borrow_mut().mount(opts))
}

pub fn update_viewport_input(handle_id: &str, width_px: f32, height_px: f32, dpr: f32, focused: bool) {
    REGISTRY.with(|reg| {
        let mut r = reg.borrow_mut();
        let _ = r.resize(handle_id, width_px, height_px, dpr);
        if focused {
            let _ = r.focus_viewport(handle_id);
        }
    });
}

pub fn is_handle_mounted(handle_id: &str) -> bool {
    REGISTRY.with(|reg| {
        reg.borrow()
            .get(handle_id)
            .is_some_and(|rec| rec.state == MountLifecycleState::Mounted)
    })
}

pub fn viewport_input_map(handle_id: &str) -> Option<ViewportInputMap> {
    REGISTRY.with(|reg| reg.borrow().get(handle_id).map(|rec| rec.input_map.clone()))
}

pub fn active_mount_count() -> usize {
    REGISTRY.with(|reg| reg.borrow().active_handles().len())
}

pub fn has_full_mount() -> bool {
    REGISTRY.with(|reg| {
        reg.borrow()
            .active_handles()
            .into_iter()
            .any(|h| h.panel_slice == PanelSlice::Full && h.state == MountLifecycleState::Mounted)
    })
}

pub fn check_not_iframe(canvas: Option<&web_sys::HtmlCanvasElement>) -> Result<(), String> {
    let window = web_sys::window().ok_or_else(|| "missing browser window".to_string())?;
    if let Ok(top) = window.top()
        && let Some(top_win) = top
        && !js_sys::Object::is(&window, &top_win)
    {
        return Err("Refusing to mount inside an <iframe>; use <canvas data-host=\"page\">.".into());
    }
    if let Some(el) = canvas
        && el.tag_name().eq_ignore_ascii_case("IFRAME")
    {
        return Err("Refusing to mount on an <iframe>; use <canvas data-host=\"page\">.".into());
    }
    Ok(())
}

pub fn stamp_canvas_attrs(canvas: &web_sys::HtmlCanvasElement, handle_id: &str, opts: &MountOptions) {
    let _ = canvas.set_attribute("data-host", "page");
    let _ = canvas.set_attribute("data-engine", ENGINE_ID);
    let _ = canvas.set_attribute("data-rpc-key", HOST_KEY);
    let _ = canvas.set_attribute("data-iframe", "false");
    let _ = canvas.set_attribute("data-coop-coep", if REQUIRES_COOP_COEP { "true" } else { "false" });
    let _ = canvas.set_attribute("data-handle-id", handle_id);
    let _ = canvas.set_attribute("data-panel-slice", opts.panel_slice.as_str());
    let _ = canvas.set_attribute("data-embedded-chrome", if opts.embedded_chrome { "true" } else { "false" });
    let _ = canvas.set_attribute("data-font-sans", FONT_FAMILY_SANS);
    let _ = canvas.set_attribute("data-font-mono", FONT_FAMILY_MONO);
    CANVAS_REF.with(|slot| {
        if slot.borrow().is_none() || opts.panel_slice == PanelSlice::Full {
            *slot.borrow_mut() = Some(canvas.clone());
        }
    });
}

pub fn find_auto_mount_canvas() -> Option<web_sys::HtmlCanvasElement> {
    check_not_iframe(None).ok()?;
    let document = web_sys::window()?.document()?;
    let el = document
        .query_selector("canvas[data-host=\"page\"][data-engine=\"fogbreak-solid\"][data-auto-mount=\"true\"]")
        .ok()
        .flatten()?;
    el.dyn_into::<web_sys::HtmlCanvasElement>().ok()
}

pub fn parse_mount_options(opts: &JsValue, default_dark: bool) -> MountOptions {
    let mut raw = parse_params(opts);
    if let Some(map) = raw.as_object_mut() {
        map.entry("engine_id").or_insert_with(|| Value::String(ENGINE_ID.to_string()));
        if !map.contains_key("panel_slice")
            && let Some(v) = map.get("panelSlice").cloned()
        {
            map.insert("panel_slice".to_string(), v);
        }
        if !map.contains_key("embedded_chrome")
            && let Some(v) = map.get("embeddedChrome").cloned()
        {
            map.insert("embedded_chrome".to_string(), v);
        }
        if !map.contains_key("dark") {
            let dark_val = map
                .get("theme")
                .and_then(Value::as_str)
                .map_or(default_dark, |t| !t.eq_ignore_ascii_case("light"));
            map.insert("dark".to_string(), Value::Bool(dark_val));
        }
        if !map.contains_key("device_pixel_ratio")
            && let Some(v) = map.get("devicePixelRatio").cloned()
        {
            map.insert("device_pixel_ratio".to_string(), v);
        }
        if !map.contains_key("viewport_id")
            && let Some(v) = map.get("viewportId").cloned()
        {
            map.insert("viewport_id".to_string(), v);
        }
        if !map.contains_key("wgpu_existing_handle")
            && let Some(v) = map.get("wgpuExistingHandle").cloned()
        {
            map.insert("wgpu_existing_handle".to_string(), v);
        }
    }
    let mut parsed = MountOptions::from_json(&raw);
    if parsed.engine_id.trim().is_empty() {
        parsed.engine_id = ENGINE_ID.to_string();
    }
    if parsed.device_pixel_ratio <= 0.0 {
        parsed.device_pixel_ratio = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio() as f32).max(1.0);
    }
    parsed
}

pub fn parse_hit_test_box(params: &Value, input_map: Option<&ViewportInputMap>, default_slice: PanelSlice) -> HitTestBox {
    let x = params.get("x").or_else(|| params.get("x0")).and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let y = params.get("y").or_else(|| params.get("y0")).and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let w_raw = params.get("width").and_then(Value::as_f64).map(|v| v as f32);
    let h_raw = params.get("height").and_then(Value::as_f64).map(|v| v as f32);
    let (w, h) = match (w_raw, h_raw) {
        (Some(w), Some(h)) => (w, h),
        _ => {
            let x1 = params.get("x1").and_then(Value::as_f64).unwrap_or(1.0) as f32;
            let y1 = params.get("y1").and_then(Value::as_f64).unwrap_or(1.0) as f32;
            ((x1 - x).abs(), (y1 - y).abs())
        }
    };
    let slice = params
        .get("panelSlice")
        .or_else(|| params.get("panel_slice"))
        .and_then(Value::as_str)
        .and_then(PanelSlice::parse)
        .unwrap_or(default_slice);

    let needs_norm = x > 1.0 || y > 1.0 || w > 1.0 || h > 1.0;
    if needs_norm && let Some(imap) = input_map {
        let mut hb = imap.hit_box_norm(x, y, x + w, y + h);
        hb.panel_slice = Some(slice);
        return hb;
    }

    HitTestBox {
        x: x.clamp(0.0, 1.0),
        y: y.clamp(0.0, 1.0),
        width: w.clamp(0.0, 1.0),
        height: h.clamp(0.0, 1.0),
        viewport_id: input_map.map(|m| m.viewport_id.clone()),
        panel_slice: Some(slice),
    }
}

pub fn boxes_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    let ax1 = a[0] + a[2];
    let ay1 = a[1] + a[3];
    let bx1 = b[0] + b[2];
    let by1 = b[1] + b[3];
    a[0] <= bx1 && ax1 >= b[0] && a[1] <= by1 && ay1 >= b[1]
}

pub fn fnv1a_checksum_hex(seed_parts: &[&[u8]]) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    let mut h3: u64 = 0x517c_c1b7_2722_0a95;
    let mut h4: u64 = 0x9e37_79b9_7f4a_7c15;
    for part in seed_parts {
        for &b in *part {
            h1 ^= u64::from(b);
            h1 = h1.wrapping_mul(0x0100_0000_01b3);
            h2 ^= u64::from(b).wrapping_add(0x37);
            h2 = h2.wrapping_mul(0x0100_0000_01b3);
            h3 = h3.rotate_left(7) ^ u64::from(b);
            h4 = h4.wrapping_add(u64::from(b)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }
    format!("{h1:016x}{h2:016x}{h3:016x}{h4:016x}")
}

pub fn hit_test_solid(
    session: &solidcraft_engine::Session,
    panel_slice: PanelSlice,
    query: &HitTestBox,
) -> HitTestResult {
    let qbox = [query.x, query.y, query.width.max(0.001), query.height.max(0.001)];
    let state = session.model.state();

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for body in &state.bodies {
        let aabb = body.mesh_bounds();
        if aabb.min.x.is_finite() && aabb.max.x.is_finite() {
            min_x = min_x.min(aabb.min.x);
            min_y = min_y.min(aabb.min.y);
            max_x = max_x.max(aabb.max.x);
            max_y = max_y.max(aabb.max.y);
        }
    }
    let span_x = (max_x - min_x).abs();
    let span_y = (max_y - min_y).abs();
    let has_bounds = min_x.is_finite() && span_x > 1e-9 && span_y > 1e-9;

    let mut hits = Vec::new();
    for (idx, body) in state.bodies.iter().enumerate() {
        let aabb = body.mesh_bounds();
        let bounds_norm = if has_bounds && aabb.min.x.is_finite() && aabb.max.x.is_finite() {
            let x = ((aabb.min.x - min_x) / span_x) as f32;
            let y = ((aabb.min.y - min_y) / span_y) as f32;
            let w = (((aabb.max.x - aabb.min.x) / span_x) as f32).max(0.02);
            let h = (((aabb.max.y - aabb.min.y) / span_y) as f32).max(0.02);
            [x.clamp(0.0, 0.98), y.clamp(0.0, 0.98), w.min(1.0), h.min(1.0)]
        } else {
            let row = (idx as f32 * 0.08).min(0.8);
            [0.05, 0.05 + row, 0.9, 0.07]
        };
        if boxes_overlap(qbox, bounds_norm) {
            hits.push(HitTarget {
                node_id: format!("body:{}", body.name),
                kind: "body".to_string(),
                label: body.name.clone(),
                bounds_norm,
                metadata: json!({
                    "featureId": body.feature,
                    "sourceName": body.source_name,
                }),
            });
        }
    }

    for (idx, sketch) in state.sketches.iter().enumerate() {
        let row = (idx as f32 * 0.06).min(0.85);
        let bounds_norm = [0.05, 0.05 + row, 0.85, 0.05];
        if boxes_overlap(qbox, bounds_norm) {
            hits.push(HitTarget {
                node_id: format!("sketch:{}", sketch.feature),
                kind: "sketch".to_string(),
                label: sketch.name.clone(),
                bounds_norm,
                metadata: json!({
                    "featureId": sketch.feature,
                    "profiles": sketch.profiles.len(),
                }),
            });
        }
    }

    for (idx, feat) in session.doc.features.iter().enumerate() {
        let row = (idx as f32 * 0.05).min(0.9);
        let bounds_norm = [0.02, 0.02 + row, 0.96, 0.045];
        if boxes_overlap(qbox, bounds_norm) {
            hits.push(HitTarget {
                node_id: format!("feature:{}", feat.id),
                kind: "feature".to_string(),
                label: feat.name.clone(),
                bounds_norm,
                metadata: json!({
                    "featureId": feat.id,
                    "suppressed": feat.suppressed,
                    "bodyNames": feat.body_names,
                }),
            });
        }
    }

    HitTestResult {
        engine_id: ENGINE_ID.to_string(),
        panel_slice,
        bbox_norm: qbox,
        hits,
    }
}

pub fn readback_receipt_solid(
    session: &solidcraft_engine::Session,
    revision: u64,
    verb: &str,
) -> ReadbackVerifiedReceipt {
    let state = session.model.state();
    let mut failing_invariants = Vec::new();
    if session.doc.name.trim().is_empty() {
        failing_invariants.push("document.name must be non-empty".to_string());
    }
    let summary = format!(
        "{}:{}:{}:{}",
        session.doc.name,
        session.doc.features.len(),
        state.bodies.len(),
        state.sketches.len()
    );
    let checksum = fnv1a_checksum_hex(&[ENGINE_ID.as_bytes(), verb.as_bytes(), summary.as_bytes()]);
    ReadbackVerifiedReceipt {
        verb: verb.to_string(),
        engine_id: ENGINE_ID.to_string(),
        verified: failing_invariants.is_empty(),
        failing_invariants,
        revision,
        checksum_sha256: Some(checksum),
    }
}

pub fn listen_host_events(canvas: &web_sys::HtmlCanvasElement, queue: CommandQueue, ctx: egui::Context) {
    let q_open = queue.clone();
    let c_open = ctx.clone();
    let on_open = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
        let Ok(custom) = ev.dyn_into::<web_sys::CustomEvent>() else { return };
        let detail = custom.detail();
        let name = Reflect::get(&detail, &"name".into())
            .ok()
            .and_then(|v| v.as_string())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "part.sc".to_string());
        if let Ok(bytes_val) = Reflect::get(&detail, &"bytes".into()) {
            let bytes = Uint8Array::new(&bytes_val).to_vec();
            if !bytes.is_empty() {
                q_open.push(HostCommand::OpenBytes { name, bytes });
                c_open.request_repaint();
            }
        }
    });
    let _ = canvas.add_event_listener_with_callback("open", on_open.as_ref().unchecked_ref());
    on_open.forget();

    let on_theme = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
        let Ok(custom) = ev.dyn_into::<web_sys::CustomEvent>() else { return };
        let detail = custom.detail();
        let dark = Reflect::get(&detail, &"dark".into())
            .ok()
            .and_then(|v| v.as_bool())
            .or_else(|| {
                Reflect::get(&detail, &"theme".into())
                    .ok()
                    .and_then(|v| v.as_string())
                    .map(|s| s.eq_ignore_ascii_case("dark"))
            });
        if let Some(dark) = dark {
            queue.push(HostCommand::SetTheme { dark });
            ctx.request_repaint();
        }
    });
    let _ = canvas.add_event_listener_with_callback("theme", on_theme.as_ref().unchecked_ref());
    on_theme.forget();
}

pub fn emit_ready(capabilities: &[String]) {
    let detail = Object::new();
    let caps = Array::new();
    for cap in capabilities {
        caps.push(&JsValue::from_str(cap));
    }
    let _ = Reflect::set(&detail, &"engineId".into(), &JsValue::from_str(ENGINE_ID));
    let _ = Reflect::set(&detail, &"hostMode".into(), &JsValue::from_str("page"));
    let _ = Reflect::set(&detail, &"capabilities".into(), &caps);
    dispatch_canvas_event("ready", &detail.into());
}

pub fn emit_dirty(dirty: bool) -> u64 {
    let changed = LAST_DIRTY.with(|slot| {
        let prev = *slot.borrow();
        if prev == Some(dirty) {
            false
        } else {
            *slot.borrow_mut() = Some(dirty);
            true
        }
    });
    let rev = REVISION.with(|r| {
        let mut v = r.borrow_mut();
        if changed {
            *v += 1;
        }
        *v
    });
    if !changed {
        return rev;
    }
    let detail = Object::new();
    let _ = Reflect::set(&detail, &"dirty".into(), &JsValue::from_bool(dirty));
    let _ = Reflect::set(&detail, &"revision".into(), &JsValue::from_f64(rev as f64));
    dispatch_canvas_event("dirty", &detail.into());
    rev
}

pub fn emit_save(name: &str, format: &str, bytes: &[u8]) {
    let detail = Object::new();
    let arr = Uint8Array::from(bytes);
    let _ = Reflect::set(&detail, &"name".into(), &JsValue::from_str(name));
    let _ = Reflect::set(&detail, &"format".into(), &JsValue::from_str(format));
    let _ = Reflect::set(&detail, &"bytes".into(), &arr.into());
    dispatch_canvas_event("save", &detail.into());
}

pub fn emit_handoff(target_shore: &str, artifact_name: &str, format: &str, bytes: &[u8]) {
    let detail = Object::new();
    let arr = Uint8Array::from(bytes);
    let _ = Reflect::set(&detail, &"targetShore".into(), &JsValue::from_str(target_shore));
    let _ = Reflect::set(&detail, &"artifactName".into(), &JsValue::from_str(artifact_name));
    let _ = Reflect::set(&detail, &"format".into(), &JsValue::from_str(format));
    let _ = Reflect::set(&detail, &"bytes".into(), &arr.into());
    dispatch_canvas_event("handoff", &detail.into());
}

pub fn emit_plugin_run(plugin_id: &str, entry: &str, params: &Value) -> Result<(), String> {
    let payload = json!({
        "engineId": ENGINE_ID,
        "pluginId": plugin_id,
        "entry": entry,
        "params": params,
    });
    let js_detail = to_js(&payload);
    dispatch_canvas_event("plugin-run", &js_detail);
    if let Some(window) = web_sys::window() {
        let init = web_sys::CustomEventInit::new();
        init.set_detail(&js_detail);
        init.set_bubbles(false);
        init.set_cancelable(false);
        if let Ok(ev) = web_sys::CustomEvent::new_with_event_init_dict("fogbreak:solid-plugin-run", &init) {
            let _ = window.dispatch_event(&ev);
        }
        if let Ok(host) = Reflect::get(&window, &JsValue::from_str(HOST_KEY))
            && let Ok(cb_val) = Reflect::get(&host, &"__onPluginRun".into())
            && let Ok(cb) = cb_val.dyn_into::<Function>()
        {
            let _ = cb.call1(&host, &js_detail);
        }
    }
    Ok(())
}

pub fn trigger_download(name: &str, bytes: &[u8]) -> Result<(), String> {
    let doc = web_sys::window().and_then(|w| w.document()).ok_or("no browser document")?;
    let parts = Array::new();
    parts.push(&Uint8Array::from(bytes));
    let opts = web_sys::BlobPropertyBag::new();
    opts.set_type("application/octet-stream");
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &opts).map_err(|e| format!("{e:?}"))?;
    let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(|e| format!("{e:?}"))?;
    let a: web_sys::HtmlAnchorElement = doc
        .create_element("a")
        .map_err(|e| format!("{e:?}"))?
        .dyn_into()
        .map_err(|_| "no anchor element".to_string())?;
    a.set_href(&url);
    a.set_download(name);
    a.click();
    let revoke = Closure::once_into_js(move || {
        let _ = web_sys::Url::revoke_object_url(&url);
    });
    if let Some(w) = web_sys::window() {
        let _ = w.set_timeout_with_callback_and_timeout_and_arguments_0(revoke.unchecked_ref(), 10_000);
    }
    Ok(())
}

pub fn open_bytes_in_tab(name: &str, media_type: &str, bytes: &[u8]) -> Result<(), String> {
    let window = web_sys::window().ok_or("no browser window")?;
    let parts = Array::new();
    parts.push(&Uint8Array::from(bytes));
    let opts = web_sys::BlobPropertyBag::new();
    opts.set_type(media_type);
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &opts).map_err(|e| format!("{e:?}"))?;
    let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(|e| format!("{e:?}"))?;
    let opened = window.open_with_url_and_target(&url, "_blank").map_err(|e| format!("{e:?}"))?;
    if opened.is_none() {
        let _ = web_sys::Url::revoke_object_url(&url);
        return Err(format!("Browser blocked opening {name}; allow pop-ups or download instead."));
    }
    let revoke = Closure::once_into_js(move || {
        let _ = web_sys::Url::revoke_object_url(&url);
    });
    let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(revoke.unchecked_ref(), 60_000);
    Ok(())
}

pub fn pick_upload(exts: &[&str]) -> Pin<Box<dyn std::future::Future<Output = Option<String>>>> {
    let accept = if exts.is_empty() {
        ".sc,.step,.stp,.iges,.igs,.stl,.obj,.3mf,.glb,.svg,.dxf,.json".to_string()
    } else {
        exts.iter().map(|e| format!(".{}", e.trim_start_matches('.'))).collect::<Vec<_>>().join(",")
    };
    Box::pin(async move {
        let doc = web_sys::window().and_then(|w| w.document())?;
        let input = doc.create_element("input").ok()?.dyn_into::<web_sys::HtmlInputElement>().ok()?;
        input.set_type("file");
        input.set_accept(&accept);
        let _ = input.set_attribute("style", "display:none");
        doc.body()?.append_child(&input).ok()?;
        let promise = js_sys::Promise::new(&mut |resolve: Function, _reject: Function| {
            let done = Closure::once_into_js(move |event: web_sys::Event| {
                let file = event.target().and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok()).and_then(|el| {
                    el.set_onchange(None);
                    el.set_oncancel(None);
                    el.remove();
                    el.files().and_then(|list| list.get(0))
                });
                let _ = resolve.call1(&JsValue::UNDEFINED, &file.map_or(JsValue::NULL, JsValue::from));
            });
            input.set_onchange(Some(done.unchecked_ref()));
            input.set_oncancel(Some(done.unchecked_ref()));
        });
        input.click();
        let val = JsFuture::from(promise).await.ok()?;
        let file = val.dyn_into::<web_sys::File>().ok()?;
        let name = file.name();
        let buf = JsFuture::from(file.array_buffer()).await.ok()?;
        let bytes = Uint8Array::new(&buf).to_vec();
        let path = format!("/upload/{name}");
        vfs::insert(&path, bytes);
        Some(path)
    })
}

fn dispatch_canvas_event(name: &str, detail: &JsValue) {
    CANVAS_REF.with(|slot| {
        let Some(canvas) = slot.borrow().as_ref().cloned() else { return };
        let init = web_sys::CustomEventInit::new();
        init.set_detail(detail);
        init.set_bubbles(false);
        init.set_cancelable(false);
        if let Ok(ev) = web_sys::CustomEvent::new_with_event_init_dict(name, &init) {
            let _ = canvas.dispatch_event(&ev);
        }
    });
}

pub fn install_rpc(queue: CommandQueue, ctx: egui::Context) {
    let Some(window) = web_sys::window() else { return };
    let handle = Object::new();
    let _ = Reflect::set(&handle, &"hostMode".into(), &JsValue::from_str("page"));
    let _ = Reflect::set(&handle, &"engineId".into(), &JsValue::from_str(ENGINE_ID));
    let _ = Reflect::set(&handle, &"requiresCoopCoep".into(), &JsValue::from_bool(REQUIRES_COOP_COEP));
    let _ = Reflect::set(&handle, &"wgpuSetup".into(), &JsValue::from_str("existing"));

    {
        let q = queue.clone();
        let c = ctx.clone();
        let f = Closure::<dyn Fn(String, JsValue) -> Promise>::new(move |method: String, params: JsValue| {
            dispatch_req(q.clone(), c.clone(), method, parse_params(&params))
        });
        let _ = Reflect::set(&handle, &"request".into(), f.as_ref().unchecked_ref());
        f.forget();
    }

    for alias in ["execute", "executeCommand"] {
        let q = queue.clone();
        let c = ctx.clone();
        let f = Closure::<dyn Fn(String, JsValue) -> Promise>::new(move |command: String, params: JsValue| {
            dispatch_req(q.clone(), c.clone(), command, parse_params(&params))
        });
        let _ = Reflect::set(&handle, &JsValue::from_str(alias), f.as_ref().unchecked_ref());
        f.forget();
    }

    for alias in ["commands", "listCommands"] {
        let f = Closure::<dyn Fn() -> Promise>::new(|| {
            future_to_promise(async {
                Ok(to_js(&all_commands_json()))
            })
        });
        let _ = Reflect::set(&handle, &JsValue::from_str(alias), f.as_ref().unchecked_ref());
        f.forget();
    }

    {
        let f = Closure::<dyn Fn(String) -> Promise>::new(|command: String| {
            future_to_promise(async move {
                let val = describe_command_json(&command);
                Ok(to_js(&val))
            })
        });
        let _ = Reflect::set(&handle, &"describeCommand".into(), f.as_ref().unchecked_ref());
        f.forget();
    }

    {
        let q = queue.clone();
        let c = ctx.clone();
        let f = Closure::<dyn Fn(JsValue) -> Promise>::new(move |steps: JsValue| {
            dispatch_req(q.clone(), c.clone(), "__execute_batch".to_string(), parse_params(&steps))
        });
        let _ = Reflect::set(&handle, &"executeBatch".into(), f.as_ref().unchecked_ref());
        f.forget();
    }

    for alias in ["docInspect", "inspect"] {
        let q = queue.clone();
        let c = ctx.clone();
        let f = Closure::<dyn Fn(JsValue) -> Promise>::new(move |params: JsValue| {
            dispatch_req(q.clone(), c.clone(), "document.inspect".to_string(), parse_params(&params))
        });
        let _ = Reflect::set(&handle, &JsValue::from_str(alias), f.as_ref().unchecked_ref());
        f.forget();
    }

    {
        let q = queue.clone();
        let c = ctx.clone();
        let f = Closure::<dyn Fn(JsValue) -> Promise>::new(move |params: JsValue| {
            dispatch_req(q.clone(), c.clone(), "__ui_inspect".to_string(), parse_params(&params))
        });
        let _ = Reflect::set(&handle, &"uiInspect".into(), f.as_ref().unchecked_ref());
        f.forget();
    }

    {
        let q = queue.clone();
        let c = ctx.clone();
        let f = Closure::<dyn Fn(JsValue) -> Promise>::new(move |val: JsValue| {
            let dark = val.as_bool().unwrap_or_else(|| {
                val.as_string().is_some_and(|s| s.eq_ignore_ascii_case("dark"))
            });
            q.push(HostCommand::SetTheme { dark });
            c.request_repaint();
            future_to_promise(async move { Ok(JsValue::from_bool(dark)) })
        });
        let _ = Reflect::set(&handle, &"setTheme".into(), f.as_ref().unchecked_ref());
        f.forget();
    }

    {
        let q = queue.clone();
        let c = ctx.clone();
        let f = Closure::<dyn Fn(JsValue) -> Promise>::new(move |params: JsValue| {
            let p = parse_params(&params);
            let width = p.get("width").and_then(Value::as_u64).unwrap_or(800).clamp(64, 2048) as usize;
            let height = p.get("height").and_then(Value::as_u64).unwrap_or(600).clamp(64, 2048) as usize;
            let q2 = q.clone();
            let c2 = c.clone();
            future_to_promise(async move {
                let (tx, rx) = std::sync::mpsc::channel();
                q2.push(HostCommand::Screenshot { width, height, tx });
                c2.request_repaint();
                loop {
                    if let Ok(res) = rx.try_recv() {
                        return match res {
                            Ok(bytes) => Ok(Uint8Array::from(bytes.as_slice()).into()),
                            Err(e) => Err(JsValue::from_str(&e)),
                        };
                    }
                    sleep_ms(16).await;
                }
            })
        });
        let _ = Reflect::set(&handle, &"screenshot".into(), f.as_ref().unchecked_ref());
        f.forget();
    }

    {
        let q = queue.clone();
        let c = ctx.clone();
        let f = Closure::<dyn Fn(String, JsValue) -> Promise>::new(move |name: String, bytes: JsValue| {
            let data = Uint8Array::new(&bytes).to_vec();
            q.push(HostCommand::OpenBytes { name, bytes: data });
            c.request_repaint();
            future_to_promise(async { Ok(JsValue::TRUE) })
        });
        let _ = Reflect::set(&handle, &"open".into(), f.as_ref().unchecked_ref());
        f.forget();
    }

    {
        let f = Closure::<dyn Fn(String, String, String, JsValue)>::new(
            |target_shore: String, artifact_name: String, format: String, bytes: JsValue| {
                let data = Uint8Array::new(&bytes).to_vec();
                emit_handoff(&target_shore, &artifact_name, &format, &data);
            },
        );
        let _ = Reflect::set(&handle, &"emitHandoff".into(), f.as_ref().unchecked_ref());
        f.forget();
    }

    install_native_io_object(&handle, &queue, &ctx);

    let _ = Reflect::set(&window, &JsValue::from_str(HOST_KEY), &handle);
}

pub fn describe_command_json(command: &str) -> Value {
    if command.eq_ignore_ascii_case("solid.setPrinterBed") {
        return json!({
            "id": "solid.setPrinterBed",
            "label": "Set Printer Bed Overlay",
            "summary": "Configure the 3D printer build volume cage, 1 mm bed margin guide, and fit status overlay.",
            "tab": "Inspect",
            "panel": "Viewport",
            "shortcut": null,
            "params": ["widthMm", "depthMm", "heightMm", "label", "fits", "clear"],
            "mutates": false,
            "undoable": false,
            "readsModel": false,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "widthMm": { "type": "number" },
                    "depthMm": { "type": "number" },
                    "heightMm": { "type": "number" },
                    "label": { "type": "string" },
                    "fits": { "type": "boolean" },
                    "clear": { "type": "boolean" }
                }
            }
        });
    }
    if command.eq_ignore_ascii_case("toolpath.setPreview") {
        return json!({
            "id": "toolpath.setPreview",
            "label": "Set Toolpath Preview Overlay",
            "summary": "Render sliced G-code layer toolpath segments up to maxLayer inside the 3D viewport.",
            "tab": "Inspect",
            "panel": "Viewport",
            "shortcut": null,
            "params": ["enabled", "maxLayer", "colorBy", "segments"],
            "mutates": false,
            "undoable": false,
            "readsModel": false,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled": { "type": "boolean" },
                    "maxLayer": { "type": "integer" },
                    "colorBy": { "type": "string" },
                    "segments": { "type": "array" }
                }
            }
        });
    }
    let specs = solidcraft_engine::cmd::command_specs();
    let spec = specs
        .iter()
        .copied()
        .find(|c| c.id == command)
        .or_else(|| specs.iter().copied().find(|c| c.id.eq_ignore_ascii_case(command)));
    let Some(spec) = spec else {
        return Value::Null;
    };
    let mut obj = json!({
        "id": spec.id,
        "label": spec.label,
        "summary": spec.label,
        "tab": spec.tab,
        "panel": spec.panel,
        "shortcut": spec.shortcut,
        "params": spec.params,
        "mutates": spec.undoable,
        "undoable": spec.undoable,
        "readsModel": spec.reads_model,
    });
    if let Some(map) = obj.as_object_mut() {
        if let Some(schema) = spec.contract.and_then(|ct| serde_json::to_value(ct.input_schema()).ok()) {
            map.insert("inputSchema".to_string(), schema);
        }
        if let Some(schema) = spec.output.and_then(|out_fn| serde_json::to_value(out_fn()).ok()) {
            map.insert("outputSchema".to_string(), schema);
        }
    }
    obj
}

pub fn all_commands_json() -> Value {
    let mut list: Vec<Value> = solidcraft_engine::cmd::command_specs()
        .into_iter()
        .map(|c| Value::String(c.id.to_string()))
        .collect();
    list.push(Value::String("solid.setPrinterBed".to_string()));
    list.push(Value::String("toolpath.setPreview".to_string()));
    Value::Array(list)
}

pub fn io_formats_json() -> Value {
    json!({
        "import": IMPORT_FORMATS,
        "export": EXPORT_FORMATS,
    })
}

fn install_native_io_object(handle: &Object, queue: &CommandQueue, ctx: &egui::Context) {
    let io_obj = Object::new();

    let formats_fn = Closure::<dyn Fn() -> Promise>::new(|| {
        future_to_promise(async {
            let arr: Vec<Value> = EXPORT_FORMATS.iter().map(|f| Value::String((*f).to_string())).collect();
            Ok(to_js(&Value::Array(arr)))
        })
    });
    let _ = Reflect::set(&io_obj, &"formats".into(), formats_fn.as_ref().unchecked_ref());
    formats_fn.forget();

    let exp_q = queue.clone();
    let exp_c = ctx.clone();
    let export_fn = Closure::<dyn Fn(String, JsValue) -> Promise>::new(move |format: String, _params: JsValue| {
        let q = exp_q.clone();
        let c = exp_c.clone();
        future_to_promise(async move {
            let (tx, rx) = channel();
            q.push(HostCommand::Export { format, tx });
            c.request_repaint();
            loop {
                match rx.try_recv() {
                    Ok(Ok(bytes)) => return Ok(Uint8Array::from(bytes.as_slice()).into()),
                    Ok(Err(e)) => return Err(JsValue::from_str(&e)),
                    Err(TryRecvError::Empty) => sleep_ms(16).await,
                    Err(TryRecvError::Disconnected) => return Err(JsValue::from_str("export request dropped")),
                }
            }
        })
    });
    let _ = Reflect::set(&io_obj, &"export".into(), export_fn.as_ref().unchecked_ref());
    export_fn.forget();

    let imp_q = queue.clone();
    let imp_c = ctx.clone();
    let import_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |detail: JsValue| {
        let q = imp_q.clone();
        let c = imp_c.clone();
        let parsed = extract_import_detail(&detail);
        future_to_promise(async move {
            let (name, bytes) = parsed.map_err(|e| JsValue::from_str(&e))?;
            let (tx, rx) = channel();
            q.push(HostCommand::Import { name, bytes, tx });
            c.request_repaint();
            loop {
                match rx.try_recv() {
                    Ok(Ok(val)) => return Ok(to_js(&val)),
                    Ok(Err(e)) => return Err(JsValue::from_str(&e)),
                    Err(TryRecvError::Empty) => sleep_ms(16).await,
                    Err(TryRecvError::Disconnected) => return Err(JsValue::from_str("import request dropped")),
                }
            }
        })
    });
    let _ = Reflect::set(&io_obj, &"import".into(), import_fn.as_ref().unchecked_ref());
    import_fn.forget();

    let _ = Reflect::set(handle, &"io".into(), &io_obj);
}

pub fn infer_solid_ext(mime: Option<&str>) -> &'static str {
    match mime.unwrap_or("").to_ascii_lowercase().as_str() {
        "model/step" | "application/step" | "application/x-step" => "step",
        "model/iges" | "application/iges" => "iges",
        "model/3mf" | "application/vnd.ms-package.3dmanufacturing-3dmodel+xml" => "3mf",
        "model/stl" | "application/sla" => "stl",
        "model/obj" => "obj",
        "model/gltf-binary" => "glb",
        _ => "sc",
    }
}

pub fn mime_for_solid_ext(ext: &str) -> &'static str {
    match ext {
        "step" | "stp" => "model/step",
        "iges" | "igs" => "model/iges",
        "3mf" => "model/3mf",
        "stl" => "model/stl",
        "obj" => "model/obj",
        "glb" => "model/gltf-binary",
        _ => "application/octet-stream",
    }
}

pub fn extract_import_from_json(params: &Value) -> Result<(String, Vec<u8>), String> {
    let mime = params.get("mimeType").and_then(Value::as_str);
    let raw_name = params
        .get("name")
        .or_else(|| params.get("filename"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let name = match raw_name {
        Some(n) if n.contains('.') => n.to_string(),
        Some(n) => format!("{n}.{}", infer_solid_ext(mime)),
        None => format!("part.{}", infer_solid_ext(mime)),
    };
    if let Some(b64) = params.get("base64").or_else(|| params.get("data")).and_then(Value::as_str) {
        let bytes = base64_decode(b64)?;
        if bytes.is_empty() {
            return Err("import requires non-empty bytes".to_string());
        }
        return Ok((name, bytes));
    }
    if let Some(arr) = params.get("bytes").and_then(Value::as_array) {
        let mut bytes = Vec::with_capacity(arr.len());
        for v in arr {
            let b = v.as_u64().ok_or_else(|| "invalid byte in import array".to_string())?;
            bytes.push(b as u8);
        }
        if bytes.is_empty() {
            return Err("import requires non-empty bytes".to_string());
        }
        return Ok((name, bytes));
    }
    if let Some(text) = params.get("text").or_else(|| params.get("content")).and_then(Value::as_str) {
        let bytes = text.as_bytes().to_vec();
        if bytes.is_empty() {
            return Err("import requires non-empty bytes".to_string());
        }
        return Ok((name, bytes));
    }
    Err("io.import requires `base64`, `data`, `bytes`, or `text`".to_string())
}

fn extract_import_detail(detail: &JsValue) -> Result<(String, Vec<u8>), String> {
    let mime = Reflect::get(detail, &"mimeType".into())
        .ok()
        .and_then(|v| v.as_string());
    let raw_name = Reflect::get(detail, &"name".into())
        .ok()
        .and_then(|v| v.as_string())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let name = match raw_name {
        Some(n) if n.contains('.') => n,
        Some(n) => format!("{n}.{}", infer_solid_ext(mime.as_deref())),
        None => format!("part.{}", infer_solid_ext(mime.as_deref())),
    };
    let bytes_val = Reflect::get(detail, &"bytes".into())
        .map_err(|_| "import requires a `bytes` Uint8Array".to_string())?;
    let bytes = Uint8Array::new(&bytes_val).to_vec();
    if bytes.is_empty() {
        return Err("import requires non-empty bytes".to_string());
    }
    Ok((name, bytes))
}

pub fn dispatch_req(queue: CommandQueue, ctx: egui::Context, method: String, params: Value) -> Promise {
    future_to_promise(async move {
        let (tx, rx) = std::sync::mpsc::channel();
        queue.push(HostCommand::Request { method, params, tx });
        ctx.request_repaint();
        loop {
            if let Ok(res) = rx.try_recv() {
                return match res {
                    Ok(v) => Ok(to_js(&v)),
                    Err(e) => Err(JsValue::from_str(&e)),
                };
            }
            sleep_ms(16).await;
        }
    })
}

pub fn parse_params(value: &JsValue) -> Value {
    if value.is_undefined() || value.is_null() {
        return json!({});
    }
    js_sys::JSON::stringify(value)
        .ok()
        .and_then(|s| s.as_string())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!({}))
}

pub async fn sleep_ms(ms: i32) {
    let promise = Promise::new(&mut |resolve: Function, _| {
        if let Some(window) = web_sys::window() {
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
        }
    });
    let _ = JsFuture::from(promise).await;
}

pub fn to_js(val: &Value) -> JsValue {
    let text = serde_json::to_string(val).unwrap_or_else(|_| "null".to_string());
    js_sys::JSON::parse(&text).unwrap_or(JsValue::NULL)
}

pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 { TABLE[b2 & 0x3f] as char } else { '=' });
    }
    out
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let clean = input.split(',').next_back().unwrap_or(input).trim();
    let mut vals = Vec::with_capacity(clean.len());
    for b in clean.bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("invalid base64 byte: {}", b as char)),
        };
        vals.push(v);
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    for chunk in vals.chunks(4) {
        if chunk.len() < 2 {
            break;
        }
        out.push((chunk[0] << 2) | (chunk[1] >> 4));
        if chunk.len() > 2 {
            out.push((chunk[1] << 4) | (chunk[2] >> 2));
        }
        if chunk.len() > 3 {
            out.push((chunk[2] << 6) | chunk[3]);
        }
    }
    Ok(out)
}

pub fn set_handle_state(handle_obj: &Object, state: MountLifecycleState) {
    let label = match state {
        MountLifecycleState::Mounted => "mounted",
        MountLifecycleState::Parked => "parked",
        MountLifecycleState::Disposed => "disposed",
    };
    let _ = Reflect::set(handle_obj, &"state".into(), &JsValue::from_str(label));
}

pub fn set_handle_slice(handle_obj: &Object, slice: PanelSlice) {
    let _ = Reflect::set(handle_obj, &"panelSlice".into(), &JsValue::from_str(slice.as_str()));
}

pub fn registry_park(handle_id: &str) -> bool {
    REGISTRY.with(|reg| reg.borrow_mut().park(handle_id))
}

pub fn registry_resume(handle_id: &str) -> bool {
    REGISTRY.with(|reg| reg.borrow_mut().resume(handle_id))
}

pub fn registry_resize(handle_id: &str, w: f32, h: f32, dpr: f32) -> bool {
    REGISTRY.with(|reg| reg.borrow_mut().resize(handle_id, w, h, dpr))
}

pub fn registry_set_slice(handle_id: &str, slice: PanelSlice) -> bool {
    REGISTRY.with(|reg| reg.borrow_mut().set_panel_slice(handle_id, slice))
}

pub fn registry_dispose(handle_id: &str) -> bool {
    REGISTRY.with(|reg| reg.borrow_mut().dispose(handle_id))
}
