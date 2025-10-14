use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::HashMap, process::Stdio, sync::Arc};
use tauri::{Emitter, Manager};
// Clipboard read is handled via arboard for now; plugin provides JS-side APIs.
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::Mutex as AsyncMutex,
    time::Duration,
};

// ===== Settings/History datatypes (MVP minimal) =====
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub engine: String,
    pub plamo: PlamoCfg,
    pub style_preset: String,
    pub glossary_path: Option<String>,
    pub timeout_ms: u64,
    #[serde(default)]
    pub quick_shortcut: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing)]
    pub double_copy: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlamoCfg {
    pub precision: String,
    pub server: bool,
    #[serde(rename = "binPath", skip_serializing_if = "Option::is_none")]
    pub bin_path: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            engine: "plamo".into(),
            plamo: PlamoCfg {
                precision: "4bit".into(),
                server: false,
                bin_path: None,
            },
            style_preset: "business".into(),
            glossary_path: None,
            timeout_ms: 60_000,
            quick_shortcut: Some("cmd-j".into()),
            double_copy: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryItem {
    pub id: String,
    pub input: String,
    pub output: String,
    pub from: Option<String>,
    pub to: String,
    pub created_at: u64,
}

// ===== Translation management =====
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranslateOptions {
    pub id: String,
    pub input: String,
    pub from: Option<String>,
    pub to: String,
    pub precision: Option<String>,
    pub style: Option<String>,
    pub glossary: Option<String>,
}

type TaskMap = Arc<AsyncMutex<HashMap<String, tokio::process::Child>>>;

#[tauri::command]
async fn translate_plamo(
    app: tauri::AppHandle,
    tasks: tauri::State<'_, TaskMap>,
    opts: TranslateOptions,
) -> Result<(), String> {
    // 実行バイナリの解決: 設定値 > 環境変数 > PATH
    let settings = read_settings_from_disk(&app);
    let bin = std::env::var("PLAMO_TRANSLATE_PATH")
        .ok()
        .or(settings.plamo.bin_path)
        .unwrap_or_else(|| "plamo-translate".into());
    let mut cmd = Command::new(bin);
    // ざっくりとした引数。実際のCLI仕様に合わせて調整する前提。
    if let Some(from) = &opts.from {
        cmd.arg("--from").arg(from);
    }
    cmd.arg("--to").arg(&opts.to);
    if let Some(p) = &opts.precision {
        cmd.arg("--precision").arg(p);
    }
    // NOTE: As of README, CLI supports --input/--from/--to/--precision. style/glossary are ignored.
    cmd.arg("--input").arg(&opts.input);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start plamo-translate: {}", e))?;

    let id = opts.id.clone();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "failed to take stdout".to_string())?;
    {
        let mut map = tasks.lock().await;
        map.insert(id.clone(), child);
    }

    // 読み取りタスク
    let app2 = app.clone();
    let tasks2 = tasks.inner().clone();
    tokio::spawn(async move {
        let reader = BufReader::new(stdout);
        let mut lines = reader.lines();
        let mut final_buf = String::new();
        while let Ok(Some(line)) = lines.next_line().await {
            final_buf.push_str(&line);
            final_buf.push('\n');
            let _ = app2.emit(&format!("translate:{}:chunk", id), line);
        }
        // 終了検知（最終文字列も送る）
        let _ = app2.emit(&format!("translate:{}:final", id), final_buf);
        let _ = app2.emit(
            &format!("translate:{}:done", id),
            serde_json::json!({"ok": true}),
        );
        let mut map = tasks2.lock().await;
        map.remove(&id);
    });

    // タイムアウト・ウォッチャ（60s）
    let app3 = app.clone();
    let tasks3 = tasks.inner().clone();
    let id2 = opts.id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60_000)).await;
        let mut map = tasks3.lock().await;
        if let Some(mut child) = map.remove(&id2) {
            let _ = child.kill().await;
            let _ = app3.emit(
                &format!("translate:{}:done", id2),
                serde_json::json!({"ok": false, "reason": "timeout"}),
            );
        }
    });
    Ok(())
}

#[tauri::command]
fn check_plamo_cli(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
    use std::process::Command as StdCommand;
    let settings = read_settings_from_disk(&app);
    let bin = std::env::var("PLAMO_TRANSLATE_PATH")
        .ok()
        .or(settings.plamo.bin_path)
        .unwrap_or_else(|| "plamo-translate".into());
    let resolved = resolve_bin_path(&bin);
    let status = StdCommand::new(&bin)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    match status {
        Ok(s) => Ok(serde_json::json!({
            "ok": s.success(),
            "bin": bin,
            "resolved": resolved,
        })),
        Err(e) => Ok(serde_json::json!({
            "ok": false,
            "bin": bin,
            "resolved": resolved,
            "error": e.to_string(),
        })),
    }
}

#[tauri::command]
async fn abort_translation(
    app: tauri::AppHandle,
    tasks: tauri::State<'_, TaskMap>,
    id: String,
) -> Result<(), String> {
    let mut map = tasks.lock().await;
    if let Some(mut child) = map.remove(&id) {
        let _ = child.kill().await;
    }
    // 明示的に中断完了を通知
    let _ = app.emit(
        &format!("translate:{}:done", id),
        serde_json::json!({"ok": false, "reason": "aborted"}),
    );
    Ok(())
}

// Settings persistence (App config dir JSON)
#[tauri::command]
fn load_settings(app: tauri::AppHandle) -> Result<Settings, String> {
    let p = app.path().app_config_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&p).map_err(|e| e.to_string())?;
    let f = p.join("settings.json");
    if !f.exists() {
        return Ok(Settings::default());
    }
    let s = std::fs::read_to_string(f).map_err(|e| e.to_string())?;
    serde_json::from_str(&s).map_err(|e| e.to_string())
}

#[tauri::command]
fn save_settings(app: tauri::AppHandle, s: Settings) -> Result<(), String> {
    let p = app.path().app_config_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&p).map_err(|e| e.to_string())?;
    let f = p.join("settings.json");
    let data = serde_json::to_string_pretty(&s).map_err(|e| e.to_string())?;
    std::fs::write(f, data).map_err(|e| e.to_string())
}

// History (append-only MVP)
#[tauri::command]
fn append_history(app: tauri::AppHandle, item: HistoryItem) -> Result<(), String> {
    let p = app.path().app_config_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&p).map_err(|e| e.to_string())?;
    let f = p.join("history.jsonl");
    let line = serde_json::to_string(&item).map_err(|e| e.to_string())? + "\n";
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(f)
        .and_then(|mut fh| std::io::Write::write_all(&mut fh, line.as_bytes()))
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn load_history(app: tauri::AppHandle) -> Result<Vec<HistoryItem>, String> {
    let p = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let f = p.join("history.jsonl");
    if !f.exists() {
        return Ok(vec![]);
    }
    let s = std::fs::read_to_string(f).map_err(|e| e.to_string())?;
    let mut out = vec![];
    for line in s.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<HistoryItem>(line) {
            out.push(v);
        }
    }
    Ok(out)
}

fn read_settings_from_disk(app: &tauri::AppHandle) -> Settings {
    let p = match app.path().app_config_dir() {
        Ok(p) => p,
        Err(_) => return Settings::default(),
    };
    let f = p.join("settings.json");
    if let Ok(s) = std::fs::read_to_string(f) {
        if let Ok(mut cfg) = serde_json::from_str::<Settings>(&s) {
            if cfg.quick_shortcut.is_none() {
                let legacy = cfg
                    .double_copy
                    .as_ref()
                    .and_then(|v| v.get("shortcut"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                cfg.quick_shortcut = legacy.or_else(|| Some("cmd-j".into()));
            }
            return cfg;
        }
    }
    Settings::default()
}

fn resolve_bin_path(bin: &str) -> Option<String> {
    use std::path::{Path, PathBuf};
    // If explicit path, canonicalize or return as-is
    if bin.contains('/') || bin.contains('\\') || Path::new(bin).is_absolute() {
        return std::fs::canonicalize(bin)
            .ok()
            .or_else(|| Some(PathBuf::from(bin)))
            .map(|p| p.to_string_lossy().into_owned());
    }
    // Search in PATH
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let mut cand = dir.join(bin);
        if cfg!(windows) {
            if !cand.exists() {
                cand = dir.join(format!("{}.exe", bin));
            }
        }
        if cand.exists() {
            return std::fs::canonicalize(&cand)
                .ok()
                .or_else(|| Some(cand))
                .map(|p| p.to_string_lossy().into_owned());
        }
    }
    None
}

fn trigger_quick_shortcut<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let text = simulate_copy_and_read();
    if text.trim().is_empty() {
        return;
    }
    let _ = app.emit("quick-shortcut", json!({ "text": text }));
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.set_focus();
    }
}

fn register_quick_shortcut<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    shortcut: &str,
) -> Result<(), tauri_plugin_global_shortcut::Error> {
    use std::str::FromStr;
    use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut};

    let gs = app.global_shortcut();
    let _ = gs.unregister_all();

    if let Ok(custom) = Shortcut::from_str(shortcut) {
        gs.on_shortcut(custom, move |app, _sc, _ev| {
            trigger_quick_shortcut(app);
        })?;
        return Ok(());
    }

    let (mods, code) = match shortcut {
        "cmd-shift-c" => {
            #[cfg(target_os = "macos")]
            {
                (Modifiers::SUPER | Modifiers::SHIFT, Code::KeyC)
            }
            #[cfg(not(target_os = "macos"))]
            {
                (Modifiers::CONTROL | Modifiers::SHIFT, Code::KeyC)
            }
        }
        "cmd-j" => {
            #[cfg(target_os = "macos")]
            {
                (Modifiers::SUPER, Code::KeyJ)
            }
            #[cfg(not(target_os = "macos"))]
            {
                (Modifiers::CONTROL, Code::KeyJ)
            }
        }
        "cmd-alt-c" => {
            #[cfg(target_os = "macos")]
            {
                (Modifiers::SUPER | Modifiers::ALT, Code::KeyC)
            }
            #[cfg(not(target_os = "macos"))]
            {
                (Modifiers::CONTROL | Modifiers::ALT, Code::KeyC)
            }
        }
        "cmd-k" => {
            #[cfg(target_os = "macos")]
            {
                (Modifiers::SUPER, Code::KeyK)
            }
            #[cfg(not(target_os = "macos"))]
            {
                (Modifiers::CONTROL, Code::KeyK)
            }
        }
        _ => {
            #[cfg(target_os = "macos")]
            {
                (Modifiers::SUPER, Code::KeyJ)
            }
            #[cfg(not(target_os = "macos"))]
            {
                (Modifiers::CONTROL, Code::KeyJ)
            }
        }
    };

    gs.on_shortcut(Shortcut::new(Some(mods), code), move |app, _sc, _ev| {
        trigger_quick_shortcut(app);
    })?;
    Ok(())
}

fn simulate_copy_and_read() -> String {
    #[cfg(target_os = "macos")]
    {
        if let Some(text) = mac_accessibility::focused_selection_text() {
            return text;
        }
    }

    #[cfg(target_os = "macos")]
    {
        mac_accessibility::show_permission_alert();
    }

    "".into()
}

#[cfg(target_os = "macos")]
mod mac_accessibility {
    use std::{ffi::c_void, ffi::CString};

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type AXUIElementRef = *mut c_void;
    type CFIndex = isize;

    #[repr(C)]
    struct CFRange {
        location: CFIndex,
        length: CFIndex,
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXUIElementCreateSystemWide() -> AXUIElementRef;
        fn AXUIElementCopyAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            value: *mut CFTypeRef,
        ) -> i32;
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const i8,
            encoding: u32,
        ) -> CFStringRef;
        fn CFUserNotificationDisplayAlert(
            timeout: f64,
            flags: u64,
            icon: CFTypeRef,
            sound: CFTypeRef,
            localization: CFTypeRef,
            alert_header: CFStringRef,
            alert_message: CFStringRef,
            default_button: CFStringRef,
            alternate_button: CFStringRef,
            other_button: CFStringRef,
            response_flags: *mut u32,
        ) -> i32;
        fn CFStringGetTypeID() -> usize;
        fn CFGetTypeID(cf: CFTypeRef) -> usize;
        fn CFStringGetLength(the_string: CFStringRef) -> CFIndex;
        fn CFStringGetCharacters(the_string: CFStringRef, range: CFRange, buffer: *mut u16);
        fn CFRelease(cf: CFTypeRef);
        static kCFAllocatorDefault: *const c_void;
    }

    const KAX_ERROR_SUCCESS: i32 = 0;
    const KCF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    pub fn focused_selection_text() -> Option<String> {
        unsafe {
            let system = AXUIElementCreateSystemWide();
            if system.is_null() {
                return None;
            }

            let focused_attr = cfstring("AXFocusedUIElement")?;
            let mut focused: CFTypeRef = std::ptr::null();
            let focused_result = AXUIElementCopyAttributeValue(system, focused_attr, &mut focused);
            CFRelease(focused_attr);
            if focused_result != KAX_ERROR_SUCCESS || focused.is_null() {
                CFRelease(system);
                return None;
            }

            let mut text_value: Option<String> = None;

            let selected_attr = cfstring("AXSelectedText");
            let mut selected: CFTypeRef = std::ptr::null();
            if let Some(attr) = selected_attr {
                if AXUIElementCopyAttributeValue(focused as AXUIElementRef, attr, &mut selected)
                    == KAX_ERROR_SUCCESS
                    && !selected.is_null()
                {
                    text_value = cfstring_to_string(selected);
                    CFRelease(selected);
                }
                CFRelease(attr);
            }

            if text_value.as_ref().map(|s| s.is_empty()).unwrap_or(true) {
                let value_attr = cfstring("AXValue");
                let mut value: CFTypeRef = std::ptr::null();
                if let Some(attr) = value_attr {
                    if AXUIElementCopyAttributeValue(focused as AXUIElementRef, attr, &mut value)
                        == KAX_ERROR_SUCCESS
                        && !value.is_null()
                    {
                        text_value = cfstring_to_string(value);
                        CFRelease(value);
                    }
                    CFRelease(attr);
                }
            }

            CFRelease(focused);
            CFRelease(system);

            text_value
        }
    }

    unsafe fn cfstring_to_string(value: CFTypeRef) -> Option<String> {
        if CFGetTypeID(value) != CFStringGetTypeID() {
            return None;
        }
        let len = CFStringGetLength(value as CFStringRef);
        if len <= 0 {
            return Some(String::new());
        }
        let mut buffer = vec![0u16; len as usize];
        CFStringGetCharacters(
            value as CFStringRef,
            CFRange {
                location: 0,
                length: len,
            },
            buffer.as_mut_ptr(),
        );
        Some(String::from_utf16_lossy(&buffer))
    }

    unsafe fn cfstring(text: &str) -> Option<CFStringRef> {
        let cstr = CString::new(text).ok()?;
        let cf =
            CFStringCreateWithCString(kCFAllocatorDefault, cstr.as_ptr(), KCF_STRING_ENCODING_UTF8);
        if cf.is_null() {
            None
        } else {
            Some(cf)
        }
    }

    pub fn show_permission_alert() {
        unsafe {
            let header = cfstring("アクセシビリティ権限が必要です");
            let message = cfstring("plamo-translate のクイック翻訳を使うにはシステム環境設定 > プライバシーとセキュリティ > アクセシビリティでアプリに許可を付与してください。");
            let button = cfstring("了解");
            if let (Some(h), Some(m), Some(b)) = (header, message, button) {
                let _ = CFUserNotificationDisplayAlert(
                    0.0,
                    0,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    h,
                    m,
                    b,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                );
                CFRelease(h);
                CFRelease(m);
                CFRelease(b);
            }
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let tasks: TaskMap = Arc::new(AsyncMutex::new(HashMap::new()));

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .manage(tasks)
        .invoke_handler(tauri::generate_handler![
            translate_plamo,
            abort_translation,
            load_settings,
            save_settings,
            append_history,
            load_history,
            check_plamo_cli,
            update_shortcut
        ])
        .setup(move |app| {
            let app_handle = app.handle();
            let cfg = read_settings_from_disk(&app_handle);
            let key = cfg.quick_shortcut.unwrap_or_else(|| "cmd-j".into());
            if let Err(e) = register_quick_shortcut(&app_handle, &key) {
                #[cfg(debug_assertions)]
                eprintln!("[global-shortcut] register failed: {}", e);
                let _ = app_handle.emit(
                    "global-shortcut:register-error",
                    serde_json::json!({
                        "message": e.to_string(),
                    }),
                );
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[tauri::command]
fn update_shortcut(app: tauri::AppHandle, shortcut: String) -> Result<(), String> {
    register_quick_shortcut(&app, &shortcut).map_err(|e| e.to_string())
}

// Clipboard commands are omitted; frontend uses navigator.clipboard.
