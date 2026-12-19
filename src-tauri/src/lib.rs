//! ==============================================================================
//! Pingツール (NewPing) - バックエンドコアモジュール (lib.rs)
//! ==============================================================================
//! 
//! 本モジュールは、Tauri v2 によるデスクトップアプリケーションのコアバックエンドです。
//! 以下の機能を提供・管理します:
//! 
//! 1. 設定ファイル管理 (`ping-list.config`, `ping-parameters.conf`)
//! 2. 結果保存先フォルダの自動解決・作成・選択・エクスプローラー連携
//! 3. 非同期並行 ICMP Ping ループの管理（ディレイ、タイムアウト、パケット自動縮小等）
//! 4. Ping統計データのCSVファイル保存
//! 5. システムトレイ常駐、最小化/復元、点滅アニメーション
//! 6. Tracerouteウィンドウの生成および一括Tracerouteの呼び出し

mod pinger;
mod traceroute;

use pinger::{ping_resolved_ip_async, resolve_target_ipv4, PingResult, PingTarget};
use std::fs;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager, State,
};
use tokio::sync::{mpsc, watch, Semaphore};
use traceroute::{
    save_traceroute_file, start_batch_traceroute, start_traceroute, stop_batch_traceroute,
    stop_traceroute, TracerouteManager,
};

/// 監視対象リスト設定ファイル名
const CONFIG_FILE_NAME: &str = "ping-list.config";
/// パラメータ設定ファイル名
const PARAMETERS_CONFIG_FILE_NAME: &str = "ping-parameters.conf";

/// アプリケーション共有状態
struct AppState {
    /// Ping監視が現在実行中かどうかを示すアトミックフラグ
    is_running: Arc<AtomicBool>,
    /// 実行中のPing非同期ループを停止するための通知チャネル送信側
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
}

/// アプリケーションの基準ディレクトリ（実行ファイル所在フォルダまたはカレントディレクトリ）を取得
pub fn get_app_base_dir() -> PathBuf {
    if let Ok(mut exe_dir) = std::env::current_exe() {
        exe_dir.pop();
        if let Ok(curr_dir) = std::env::current_dir() {
            // 開発時の target/debug 実行時はプロジェクトルート(curr_dir)を優先
            if exe_dir.to_string_lossy().contains("target") {
                return curr_dir;
            }
        }
        // macOSの .app バンドル内の場合 (Contents/MacOS)、.app の親ディレクトリ（実行配置場所）を基準にする
        #[cfg(target_os = "macos")]
        {
            if exe_dir.ends_with("Contents/MacOS") {
                if let Some(app_bundle) = exe_dir.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
                    return app_bundle.to_path_buf();
                }
            }
        }
        return exe_dir;
    }
    if let Ok(curr_dir) = std::env::current_dir() {
        return curr_dir;
    }
    PathBuf::from(".")
}

/// 指定された保存先フォルダパスを解決
/// - macOSの場合: 書類フォルダ (~/Documents) 配下の 'result' フォルダを基準とし、存在しなければ自動作成
/// - Windows等の場合: ツール配下の 'result' フォルダを基準とする
pub fn resolve_save_dir(custom_dir: Option<&str>) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let docs_dir = std::env::var("HOME")
            .map(|h| PathBuf::from(h).join("Documents"))
            .unwrap_or_else(|_| get_app_base_dir());

        let target = match custom_dir {
            Some(d) if !d.trim().is_empty() => {
                let trimmed = d.trim();
                let path = PathBuf::from(trimmed);
                if path.is_absolute() {
                    path
                } else if trimmed == "result" || trimmed == "./result" {
                    docs_dir.join("result")
                } else {
                    docs_dir.join(path)
                }
            }
            _ => docs_dir.join("result"),
        };

        if !target.exists() {
            let _ = std::fs::create_dir_all(&target);
        }
        target
    }

    #[cfg(not(target_os = "macos"))]
    {
        let base_dir = get_app_base_dir();
        match custom_dir {
            Some(d) if !d.trim().is_empty() => {
                let path = PathBuf::from(d.trim());
                if path.is_absolute() {
                    path
                } else {
                    base_dir.join(path)
                }
            }
            _ => base_dir.join("result"),
        }
    }
}

/// ping-list.config のファイルパスを取得
fn get_config_path() -> PathBuf {
    let base_dir = get_app_base_dir();
    let path = base_dir.join(CONFIG_FILE_NAME);
    if path.exists() {
        return path;
    }
    if let Ok(curr_dir) = std::env::current_dir() {
        let p = curr_dir.join(CONFIG_FILE_NAME);
        if p.exists() {
            return p;
        }
    }
    if let Ok(mut exe_dir) = std::env::current_exe() {
        exe_dir.pop();
        let p = exe_dir.join(CONFIG_FILE_NAME);
        if p.exists() {
            return p;
        }
    }
    path
}

/// ping-list.config の内容を読み込む
#[tauri::command]
fn load_config() -> Result<String, String> {
    let path = get_config_path();
    if path.exists() {
        fs::read_to_string(&path).map_err(|e| format!("Failed to read config: {}", e))
    } else {
        Ok(String::new())
    }
}

/// ping-list.config が存在するかチェック
#[tauri::command]
fn config_exists() -> bool {
    get_config_path().exists()
}

/// ping-list.config を保存
#[tauri::command]
fn save_config(content: String) -> Result<(), String> {
    let path = get_config_path();
    fs::write(&path, content).map_err(|e| format!("Failed to write config: {}", e))
}

/// ping-parameters.conf のファイルパスを取得
fn get_parameters_config_path() -> PathBuf {
    let base_dir = get_app_base_dir();
    let path = base_dir.join(PARAMETERS_CONFIG_FILE_NAME);
    if path.exists() {
        return path;
    }
    if let Ok(curr_dir) = std::env::current_dir() {
        let p = curr_dir.join(PARAMETERS_CONFIG_FILE_NAME);
        if p.exists() {
            return p;
        }
    }
    if let Ok(mut exe_dir) = std::env::current_exe() {
        exe_dir.pop();
        let p = exe_dir.join(PARAMETERS_CONFIG_FILE_NAME);
        if p.exists() {
            return p;
        }
    }
    path
}

/// ping-parameters.conf の内容を読み込む
#[tauri::command]
fn load_parameters_config() -> Result<String, String> {
    let path = get_parameters_config_path();
    if path.exists() {
        fs::read_to_string(&path).map_err(|e| format!("Failed to read parameters config: {}", e))
    } else {
        Ok(String::new())
    }
}

/// ping-parameters.conf が存在するかチェック
#[tauri::command]
fn parameters_config_exists() -> bool {
    get_parameters_config_path().exists()
}

/// ping-parameters.conf を保存
#[tauri::command]
fn save_parameters_config(content: String) -> Result<(), String> {
    let path = get_parameters_config_path();
    fs::write(&path, content).map_err(|e| format!("Failed to write parameters config: {}", e))
}

// ------------------------------------------------------------------------------
// システムトレイアイコン・状態管理
// ------------------------------------------------------------------------------
const TRAY_ID: &str = "main-tray";
const TRAY_TOOLTIP_IDLE: &str = "Pingツール - 停止中 (待機中)";
const TRAY_TOOLTIP_RUNNING: &str = "Pingツール - 実行中 (Ping監視中)";

/// デコード済みトレイアイコンRGBAキャッシュ（600ms点滅時の毎フレームPNG再デコードおよびバッファ複製を排除）
static TRAY_IDLE_ICON_CACHE: OnceLock<(Vec<u8>, u32, u32)> = OnceLock::new();
static TRAY_RUNNING_GREEN_ICON_CACHE: OnceLock<(Vec<u8>, u32, u32)> = OnceLock::new();
static TRAY_RUNNING_RED_ICON_CACHE: OnceLock<(Vec<u8>, u32, u32)> = OnceLock::new();

fn decode_icon_once(cache: &'static OnceLock<(Vec<u8>, u32, u32)>, bytes: &[u8], name: &str) -> tauri::image::Image<'static> {
    let (rgba, width, height) = cache.get_or_init(|| {
        let img = tauri::image::Image::from_bytes(bytes).expect(name);
        (img.rgba().to_vec(), img.width(), img.height())
    });
    tauri::image::Image::new(rgba.as_slice(), *width, *height)
}

/// 停止中（アイドル時）のグレートレイアイコン画像
fn get_tray_idle_icon() -> tauri::image::Image<'static> {
    decode_icon_once(&TRAY_IDLE_ICON_CACHE, include_bytes!("../icons/tray-idle.png"), "idle icon")
}

/// 実行中アニメーション用の緑色トレイアイコン画像
fn get_tray_running_green_icon() -> tauri::image::Image<'static> {
    decode_icon_once(
        &TRAY_RUNNING_GREEN_ICON_CACHE,
        include_bytes!("../icons/tray-running-green.png"),
        "running green icon",
    )
}

/// 実行中アニメーション用の赤色トレイアイコン画像
fn get_tray_running_red_icon() -> tauri::image::Image<'static> {
    decode_icon_once(
        &TRAY_RUNNING_RED_ICON_CACHE,
        include_bytes!("../icons/tray-running-red.png"),
        "running red icon",
    )
}

/// システムトレイアイコンおよびツールチップの表示状態を更新
fn update_tray_state(app_handle: &tauri::AppHandle, running: bool) {
    if let Some(tray) = app_handle.tray_by_id(TRAY_ID) {
        if running {
            let _ = tray.set_icon(Some(get_tray_running_green_icon()));
            let _ = tray.set_tooltip(Some(TRAY_TOOLTIP_RUNNING));
        } else {
            let _ = tray.set_icon(Some(get_tray_idle_icon()));
            let _ = tray.set_tooltip(Some(TRAY_TOOLTIP_IDLE));
        }
    }
}

/// Ping監視が現在実行中かどうかを確認するコマンド
#[tauri::command]
fn is_pinging(state: State<'_, AppState>) -> bool {
    state.is_running.load(Ordering::SeqCst)
}

/// Ping監視を停止するコマンド
#[tauri::command]
async fn stop_ping(app_handle: tauri::AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    // 停止チャネルへ通知を送信してループを終了させる
    if let Some(tx) = state.stop_tx.lock().unwrap().take() {
        let _ = tx.send(true);
    }
    state.is_running.store(false, Ordering::SeqCst);
    update_tray_state(&app_handle, false);
    Ok(())
}

/// Ping監視を開始するコマンド
/// 
/// 指定されたターゲットリスト、間隔、タイムアウト、ディレイ、パケットサイズ等のパラメータに基づいて
/// 非同期Pingワーカータスクを起動し、定期的に結果をフロントエンドへ `ping-result` イベントで送信します。
#[tauri::command]
async fn start_ping(
    targets: Vec<PingTarget>,
    interval_ms: Option<u64>,
    timeout_ms: Option<u32>,
    delay_ms: Option<u64>,
    packet_size: Option<u32>,
    auto_decrease_size: Option<bool>,
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    // 既に実行中のPingタスクがあれば停止通知を送る
    if let Some(tx) = state.stop_tx.lock().unwrap().take() {
        let _ = tx.send(true);
    }

    if targets.is_empty() {
        state.is_running.store(false, Ordering::SeqCst);
        update_tray_state(&app_handle, false);
        return Err("No targets configured".into());
    }

    // 停止シグナル用の watch チャネルを生成
    let (stop_tx, mut stop_rx) = watch::channel(false);
    *state.stop_tx.lock().unwrap() = Some(stop_tx);
    state.is_running.store(true, Ordering::SeqCst);
    update_tray_state(&app_handle, true);

    // トレイアイコン点滅タスク（実行中は緑と赤を600ms間隔で交互に切り替え）
    let tray_app_handle = app_handle.clone();
    let mut tray_stop_rx = stop_rx.clone();
    tokio::spawn(async move {
        let mut show_green = true;
        let mut blink_interval = tokio::time::interval(tokio::time::Duration::from_millis(600));
        blink_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = tray_stop_rx.changed() => {
                    if *tray_stop_rx.borrow() {
                        break;
                    }
                }
                _ = blink_interval.tick() => {
                    if let Some(tray) = tray_app_handle.tray_by_id(TRAY_ID) {
                        let icon = if show_green {
                            get_tray_running_green_icon()
                        } else {
                            get_tray_running_red_icon()
                        };
                        let _ = tray.set_icon(Some(icon));
                        show_green = !show_green;
                    }
                }
            }
        }

        // 停止時はグレートレイアイコンに戻す
        if let Some(tray) = tray_app_handle.tray_by_id(TRAY_ID) {
            let _ = tray.set_icon(Some(get_tray_idle_icon()));
            let _ = tray.set_tooltip(Some(TRAY_TOOLTIP_IDLE));
        }
    });

    let is_running_clone = state.is_running.clone();
    let app_handle_clone = app_handle.clone();
    let interval_val = interval_ms.unwrap_or(1000).max(100);
    let timeout_val = timeout_ms.unwrap_or(1000).max(50);
    let delay_val = delay_ms.unwrap_or(50).min(1000);
    let initial_packet_size = packet_size.unwrap_or(32).clamp(32, 10000);
    let auto_decrease = auto_decrease_size.unwrap_or(false);

    // メインのPing実行ループタスク
    tokio::spawn(async move {
        let mut current_packet_size = initial_packet_size;
        let mut all_ok_reached = false;
        let mut interval = tokio::time::interval(tokio::time::Duration::from_millis(interval_val));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // ターゲットごとの連続NG回数カウント
        let mut consecutive_ng_counts: Vec<u32> = vec![0; targets.len()];

        // 同時実行Pingの上限（多数ターゲット一斉実行時のOSスレッド・プロセス枯渇を防止）
        const MAX_CONCURRENT_PINGS: usize = 64;
        let ping_semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_PINGS));

        // Ping結果を最大16ms窓 / 64件単位でバッチ集約してフロントエンドへIPC配信するタスク
        let (batch_tx, mut batch_rx) = mpsc::unbounded_channel::<PingResult>();
        let emitter_app_handle = app_handle.clone();
        let emitter_handle = tokio::spawn(async move {
            const MAX_BATCH_SIZE: usize = 64;
            const BATCH_WINDOW_MS: u64 = 16;
            let mut buffer: Vec<PingResult> = Vec::with_capacity(MAX_BATCH_SIZE);

            while let Some(first) = batch_rx.recv().await {
                buffer.clear();
                buffer.push(first);

                let deadline = tokio::time::Instant::now()
                    + tokio::time::Duration::from_millis(BATCH_WINDOW_MS);

                while buffer.len() < MAX_BATCH_SIZE {
                    match tokio::time::timeout_at(deadline, batch_rx.recv()).await {
                        Ok(Some(item)) => buffer.push(item),
                        Ok(None) | Err(_) => break,
                    }
                }

                let _ = emitter_app_handle.emit("ping-results-batch", &buffer);
            }
        });

        // 事前に全ターゲットのIPv4アドレスを非同期並行解決（同期DNS待ちによるメインループブロックを排除）
        let resolved_ips: Arc<Mutex<Vec<Option<Ipv4Addr>>>> =
            Arc::new(Mutex::new(vec![None; targets.len()]));
        {
            let mut resolve_handles = Vec::with_capacity(targets.len());
            for (idx, target) in targets.iter().enumerate() {
                // IPv4リテラルはスレッド起動不要で即座にパース
                if let Ok(ip) = target.ip.trim().parse::<Ipv4Addr>() {
                    resolved_ips.lock().unwrap()[idx] = Some(ip);
                    continue;
                }
                let ip_str = target.ip.clone();
                let cache = resolved_ips.clone();
                resolve_handles.push(tokio::task::spawn_blocking(move || {
                    if let Some(ipv4) = resolve_target_ipv4(&ip_str) {
                        cache.lock().unwrap()[idx] = Some(ipv4);
                    }
                }));
            }
            for h in resolve_handles {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = h => {}
                }
            }
        }

        if *stop_rx.borrow() {
            drop(batch_tx);
            let _ = emitter_handle.await;
            is_running_clone.store(false, Ordering::SeqCst);
            update_tray_state(&app_handle_clone, false);
            return;
        }

        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    let round_packet_size = current_packet_size;
                    let round_is_adjusting = auto_decrease && !all_ok_reached;
                    let mut handles = Vec::with_capacity(targets.len());

                    // 全監視対象へPingを非同期並行送信
                    for (idx, target) in targets.iter().enumerate() {
                        let t_id = target.id.clone();
                        let ip_for_res = target.ip.clone();
                        let mut task_stop_rx = stop_rx.clone();
                        let target_delay = if delay_val > 0 { idx as u64 * delay_val } else { 0 };
                        let cached_ipv4 = resolved_ips.lock().unwrap()[idx];
                        let dns_cache = resolved_ips.clone();
                        let sem = ping_semaphore.clone();
                        let tx = batch_tx.clone();

                        let handle = tokio::spawn(async move {
                            // 設定されたディレイ（時間差）だけ待機
                            if target_delay > 0 {
                                tokio::select! {
                                    _ = task_stop_rx.changed() => {
                                        if *task_stop_rx.borrow() {
                                            return (idx, false);
                                        }
                                    }
                                    _ = tokio::time::sleep(tokio::time::Duration::from_millis(target_delay)) => {}
                                }
                            }

                            if *task_stop_rx.borrow() {
                                return (idx, false);
                            }

                            // 同時実行数制限セマフォを取得（停止要求にも即応）
                            let _permit = tokio::select! {
                                _ = task_stop_rx.changed() => {
                                    if *task_stop_rx.borrow() {
                                        return (idx, false);
                                    }
                                    match sem.acquire().await {
                                        Ok(p) => p,
                                        Err(_) => return (idx, false),
                                    }
                                }
                                res = sem.acquire() => {
                                    match res {
                                        Ok(p) => p,
                                        Err(_) => return (idx, false),
                                    }
                                }
                            };

                            if *task_stop_rx.borrow() {
                                return (idx, false);
                            }

                            // 未解決ホストは自身のタスク内で非同期DNS再解決（他ターゲットをブロックしない）
                            let target_ipv4 = if let Some(ipv4) = cached_ipv4 {
                                Some(ipv4)
                            } else {
                                let lookup_ip = ip_for_res.clone();
                                let resolved = tokio::task::spawn_blocking(move || {
                                    resolve_target_ipv4(&lookup_ip)
                                })
                                .await
                                .unwrap_or(None);
                                if let Some(ipv4) = resolved {
                                    dns_cache.lock().unwrap()[idx] = Some(ipv4);
                                }
                                resolved
                            };

                            if *task_stop_rx.borrow() {
                                return (idx, false);
                            }

                            // OS別に最適化された非同期ICMP Pingを実行
                            let (success, rtt_ms, is_fallback) = if let Some(ipv4) = target_ipv4 {
                                ping_resolved_ip_async(ipv4, timeout_val, round_packet_size).await
                            } else {
                                (false, None, false)
                            };

                            if !*task_stop_rx.borrow() {
                                let now_ts = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_millis() as u64;

                                let result = PingResult {
                                    id: t_id,
                                    ip: ip_for_res,
                                    success,
                                    rtt_ms,
                                    timestamp: now_ts,
                                    packet_size: round_packet_size,
                                    is_adjusting: round_is_adjusting,
                                    is_fallback,
                                };
                                // バッチ送信用チャネルへ投入
                                let _ = tx.send(result);
                            }

                            (idx, success)
                        });
                        handles.push(handle);
                    }

                    // この回の全ターゲットPing完了を待機して連続NG状態を集計
                    let mut round_has_ng = false;
                    for handle in handles {
                        if let Ok((idx, success)) = handle.await {
                            if success {
                                consecutive_ng_counts[idx] = 0;
                            } else {
                                consecutive_ng_counts[idx] += 1;
                                round_has_ng = true;
                            }
                        }
                    }

                    if *stop_rx.borrow() {
                        break;
                    }

                    if !round_has_ng {
                        all_ok_reached = true;
                    } else if auto_decrease && current_packet_size > 32 {
                        // いずれかの対象で3回以上連続NGが発生した場合、パケットサイズを1バイトずつ縮小
                        let any_three_consecutive_ng = consecutive_ng_counts.iter().any(|&c| c >= 3);
                        if any_three_consecutive_ng {
                            current_packet_size = current_packet_size.saturating_sub(1).max(32);
                            let _ = app_handle.emit("packet-size-changed", current_packet_size);
                        }
                    }
                }
            }
        }
        drop(batch_tx);
        let _ = emitter_handle.await;
        is_running_clone.store(false, Ordering::SeqCst);
        update_tray_state(&app_handle_clone, false);
    });

    Ok(())
}

/// デフォルトの結果保存先フォルダパスを取得するコマンド
#[tauri::command]
fn get_default_save_dir() -> Result<String, String> {
    Ok(resolve_save_dir(None).to_string_lossy().to_string())
}

/// Ping統計CSVファイルを指定保存先フォルダへ書き込むコマンド（フォルダがなければ自動作成）
#[tauri::command]
fn save_stats_file(filename: String, content: String, save_dir: Option<String>) -> Result<String, String> {
    let target_dir = resolve_save_dir(save_dir.as_deref());
    if !target_dir.exists() {
        fs::create_dir_all(&target_dir)
            .map_err(|e| format!("保存先フォルダの作成に失敗しました ({}): {}", target_dir.display(), e))?;
    }
    let save_path = target_dir.join(&filename);
    fs::write(&save_path, content.as_bytes()).map_err(|e| format!("ファイル保存に失敗しました: {}", e))?;
    Ok(save_path.to_string_lossy().to_string())
}

/// Windowsネイティブのフォルダ選択ダイアログを開き、ユーザーが選択したフォルダパスを返すコマンド
#[tauri::command]
async fn select_folder(default_path: Option<String>) -> Result<Option<String>, String> {
    tokio::task::spawn_blocking(move || {
        let initial_dir = match default_path {
            Some(d) if !d.trim().is_empty() => resolve_save_dir(Some(&d)).to_string_lossy().to_string(),
            _ => resolve_save_dir(None).to_string_lossy().to_string(),
        };

        #[cfg(target_os = "windows")]
        {
            use std::ffi::c_void;
            use windows_sys::Win32::Foundation::{HWND, LPARAM};
            use windows_sys::Win32::System::Com::{
                CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
            };
            use windows_sys::Win32::UI::Shell::{
                SHBrowseForFolderW, SHGetPathFromIDListW, BFFM_INITIALIZED, BFFM_SETSELECTIONW,
                BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW,
            };
            use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;

            struct ComGuard(bool);
            impl Drop for ComGuard {
                fn drop(&mut self) {
                    if self.0 {
                        unsafe { CoUninitialize() };
                    }
                }
            }

            unsafe extern "system" fn browse_callback(
                hwnd: HWND,
                umsg: u32,
                _lparam: LPARAM,
                lpdata: LPARAM,
            ) -> i32 {
                if umsg == BFFM_INITIALIZED && lpdata != 0 {
                    SendMessageW(hwnd, BFFM_SETSELECTIONW, 1, lpdata);
                }
                0
            }

            let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
            let _com_guard = ComGuard(hr >= 0);

            let title_wide: Vec<u16> = "結果保存先フォルダを選択してください"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let init_dir_wide: Vec<u16> = initial_dir
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut display_name = [0u16; 260];

            let bi = BROWSEINFOW {
                hwndOwner: std::ptr::null_mut(),
                pidlRoot: std::ptr::null_mut(),
                pszDisplayName: display_name.as_mut_ptr(),
                lpszTitle: title_wide.as_ptr(),
                ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
                lpfn: Some(browse_callback),
                lParam: if initial_dir.is_empty() {
                    0
                } else {
                    init_dir_wide.as_ptr() as LPARAM
                },
                iImage: 0,
            };

            let pidl = unsafe { SHBrowseForFolderW(&bi) };
            if pidl.is_null() {
                return Ok(None);
            }

            let mut path_buf = [0u16; 1024];
            let ok = unsafe { SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr()) };
            unsafe { CoTaskMemFree(pidl as *const c_void) };

            if ok != 0 {
                let len = path_buf.iter().position(|&c| c == 0).unwrap_or(path_buf.len());
                let path_str = String::from_utf16_lossy(&path_buf[..len]);
                if path_str.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(path_str))
                }
            } else {
                Ok(None)
            }
        }
        #[cfg(target_os = "macos")]
        {
            // AppleScript で Finder の標準フォルダ選択ダイアログを表示
            let script = format!(
                "try\n\
                    tell application \"System Events\"\n\
                        activate\n\
                        set selectedFolder to choose folder with prompt \"結果保存先フォルダを選択してください\" default location POSIX file \"{}\"\n\
                        POSIX path of selectedFolder\n\
                    end tell\n\
                on error\n\
                    \"\"\n\
                end try",
                initial_dir.replace('\"', "\\\"")
            );

            let output = std::process::Command::new("osascript")
                .args(["-e", &script])
                .output()
                .map_err(|e| format!("フォルダ選択ダイアログの起動に失敗しました: {}", e))?;

            if output.status.success() {
                let path_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if path_str.is_empty() {
                    Ok(None)
                } else {
                    let cleaned = path_str.trim_end_matches('/').to_string();
                    Ok(Some(cleaned))
                }
            } else {
                let err_str = String::from_utf8_lossy(&output.stderr);
                Err(format!("フォルダ選択に失敗しました: {}", err_str))
            }
        }
        #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
        {
            Ok(None)
        }
    })
    .await
    .unwrap_or_else(|e| Err(format!("タスクエラー: {}", e)))
}

/// 指定フォルダ（またはツール配下の保存フォルダ）をOS標準のエクスプローラーで開くコマンド
#[tauri::command]
fn open_folder(path: Option<String>) -> Result<(), String> {
    let target_dir = resolve_save_dir(path.as_deref());
    if !target_dir.exists() {
        let _ = fs::create_dir_all(&target_dir);
    }
    let path_to_open = if target_dir.exists() {
        target_dir
    } else {
        get_app_base_dir()
    };

    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer")
            .arg(path_to_open)
            .spawn()
            .map_err(|e| format!("エクスプローラーの起動に失敗しました: {}", e))?;
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = std::process::Command::new("open")
            .arg(path_to_open)
            .spawn()
            .map_err(|e| format!("フォルダを開くのに失敗しました: {}", e))?;
    }
    Ok(())
}

/// アプリケーションを完全終了するコマンド
#[tauri::command]
fn exit_app(app_handle: tauri::AppHandle) {
    // Traceroute等の他ウィンドウをすべて閉じてから終了
    for (_, win) in app_handle.webview_windows() {
        let _ = win.close();
    }
    app_handle.exit(0);
}

/// URLエンコードヘルパー関数（Webviewクエリパラメータ生成用）
fn url_encode(input: &str) -> String {
    let mut result = String::new();
    for b in input.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                result.push(b as char);
            }
            _ => {
                result.push_str(&format!("%{:02X}", b));
            }
        }
    }
    result
}

/// 個別ターゲット用のTracerouteサブウィンドウを新規作成・表示するコマンド
#[tauri::command]
async fn open_traceroute_window(
    target_id: String,
    target_ip: String,
    target_name: String,
    timeout_secs: Option<u64>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let sanitized_id = target_id.replace(|c: char| !c.is_alphanumeric() && c != '-', "_");
    let window_label = format!("tr-{}", sanitized_id);

    // 既にウィンドウが開いていればフォーカスを当てる
    if let Some(existing) = app_handle.get_webview_window(&window_label) {
        let _ = existing.show();
        let _ = existing.unminimize();
        let _ = existing.set_focus();
        return Ok(());
    }

    let timeout_val = timeout_secs.unwrap_or(60).clamp(10, 300);
    let query = format!(
        "id={}&ip={}&name={}&timeout={}",
        url_encode(&target_id),
        url_encode(&target_ip),
        url_encode(&target_name),
        timeout_val
    );
    let url = format!("traceroute.html?{}", query);
    let title = format!("Traceroute - {} ({})", target_name, target_ip);
    let builder = tauri::WebviewWindowBuilder::new(
        &app_handle,
        &window_label,
        tauri::WebviewUrl::App(url.into()),
    )
    .title(&title)
    .inner_size(760.0, 600.0)
    .min_inner_size(500.0, 400.0)
    .resizable(true)
    .visible(false);

    // メインウィンドウと同じディスプレイ（モニター）の中央に表示位置を決定
    let target_pos = if let Some(main_win) = app_handle.get_webview_window("main") {
        let maybe_monitor = main_win.current_monitor().ok().flatten().or_else(|| {
            if let Ok(main_pos) = main_win.outer_position() {
                if let Ok(monitors) = app_handle.available_monitors() {
                    monitors.into_iter().find(|m| {
                        let mp = m.position();
                        let ms = m.size();
                        main_pos.x >= mp.x
                            && main_pos.x < mp.x + ms.width as i32
                            && main_pos.y >= mp.y
                            && main_pos.y < mp.y + ms.height as i32
                    })
                } else {
                    None
                }
            } else {
                None
            }
        });

        if let Some(monitor) = maybe_monitor {
            let mon_pos = monitor.position();
            let mon_sz = monitor.size();
            let scale = monitor.scale_factor();
            let win_w = (760.0 * scale) as i32;
            let win_h = (600.0 * scale) as i32;
            let px = mon_pos.x + (mon_sz.width as i32 - win_w) / 2;
            let py = mon_pos.y + (mon_sz.height as i32 - win_h) / 2;
            Some(tauri::PhysicalPosition::new(px, py))
        } else {
            None
        }
    } else {
        None
    };

    let window = builder
        .build()
        .map_err(|e| format!("Tracerouteウィンドウの作成に失敗しました: {}", e))?;

    if let Some(pos) = target_pos {
        let _ = window.set_position(tauri::Position::Physical(pos));
    } else {
        let _ = window.center();
    }

    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();

    Ok(())
}

/// 指定ウィンドウを閉じるコマンド
#[tauri::command]
fn close_window(window: tauri::Window, app_handle: tauri::AppHandle) -> Result<(), String> {
    if window.label() == "main" {
        for (label, win) in app_handle.webview_windows() {
            if label != "main" {
                let _ = win.close();
            }
        }
    }
    window.close().map_err(|e| format!("ウィンドウを閉じるのに失敗しました: {}", e))
}

/// 実行ファイルを起動したフォルダ（フォアグラウンドウィンドウまたはカーソル位置）の座標を取得
#[cfg(windows)]
fn get_launch_point() -> Option<(i32, i32)> {
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow, GetWindowRect};

    unsafe {
        // 1. まず現在のフォアグラウンドウィンドウ（実行ファイルを起動したエクスプローラー等）の中心座標を試行
        let hwnd = GetForegroundWindow();
        if hwnd != 0 as HWND {
            let mut rect: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd, &mut rect) != 0 && rect.right > rect.left && rect.bottom > rect.top {
                let cx = rect.left + (rect.right - rect.left) / 2;
                let cy = rect.top + (rect.bottom - rect.top) / 2;
                return Some((cx, cy));
            }
        }

        // 2. マウスカーソル位置（ダブルクリックした場所）の座標を試行
        let mut pt: POINT = std::mem::zeroed();
        if GetCursorPos(&mut pt) != 0 {
            return Some((pt.x, pt.y));
        }
    }
    None
}

#[cfg(not(windows))]
fn get_launch_point() -> Option<(i32, i32)> {
    None
}

/// 起動元ディスプレイ（マルチディスプレイ環境でフォルダが存在するモニター）を特定
fn find_launch_monitor(app: &tauri::AppHandle) -> Option<tauri::Monitor> {
    let monitors = app.available_monitors().ok()?;
    if monitors.is_empty() {
        return None;
    }

    if let Some((x, y)) = get_launch_point() {
        for monitor in &monitors {
            let pos = monitor.position();
            let size = monitor.size();
            if x >= pos.x
                && x < pos.x + size.width as i32
                && y >= pos.y
                && y < pos.y + size.height as i32
            {
                return Some(monitor.clone());
            }
        }
    }

    app.primary_monitor().ok().flatten().or_else(|| monitors.into_iter().next())
}

/// Tauri アプリケーション初期化・メインループ実行エントリ関数
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app_state = AppState {
        is_running: Arc::new(AtomicBool::new(false)),
        stop_tx: Mutex::new(None),
    };

    tauri::Builder::default()
        .manage(app_state)
        .manage(Arc::new(TracerouteManager::new()))
        .setup(|app| {
            // システムトレイメニューの構築
            let show_i = MenuItem::with_id(app, "show", "表示", true, None::<&str>)?;
            let start_ping_i = MenuItem::with_id(app, "tray_start_ping", "Ping監視開始", true, None::<&str>)?;
            let stop_ping_i = MenuItem::with_id(app, "tray_stop_ping", "Ping監視停止", true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", "終了", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_i, &start_ping_i, &stop_ping_i, &quit_i])?;

            let _tray = TrayIconBuilder::with_id(TRAY_ID)
                .icon(get_tray_idle_icon())
                .tooltip(TRAY_TOOLTIP_IDLE)
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "tray_start_ping" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.emit("tray-start-ping", ());
                        }
                    }
                    "tray_stop_ping" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.emit("tray-stop-ping", ());
                        }
                    }
                    "quit" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.unminimize();
                            let _ = window.set_focus();
                            let _ = window.emit("request-close", ());
                        } else {
                            for (_, win) in app.webview_windows() {
                                 let _ = win.close();
                            }
                            app.exit(0);
                        }
                    }
                    "show" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.unminimize();
                            let _ = window.set_focus();
                        }
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(window) = app.get_webview_window("main") {
                            let is_visible = window.is_visible().unwrap_or(false);
                            let is_minimized = window.is_minimized().unwrap_or(false);
                            if is_visible && !is_minimized {
                                let _ = window.hide();
                            } else {
                                let _ = window.show();
                                let _ = window.unminimize();
                                let _ = window.set_focus();
                            }
                        }
                    }
                })
                .build(app)?;

            // メインウィンドウのディスプレイ配置と初期表示
            if let Some(window) = app.get_webview_window("main") {
                if let Some(monitor) = find_launch_monitor(app.handle()) {
                    let mon_pos = monitor.position();
                    let mon_sz = monitor.size();
                    let scale = monitor.scale_factor();
                    let win_w = (1000.0 * scale) as i32;
                    let win_h = (680.0 * scale) as i32;
                    let px = mon_pos.x + (mon_sz.width as i32 - win_w) / 2;
                    let py = mon_pos.y + (mon_sz.height as i32 - win_h) / 2;
                    let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(px, py)));
                } else {
                    let _ = window.center();
                }

                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();

                let w_clone = window.clone();
                let app_handle_clone = app.handle().clone();
                window.on_window_event(move |event| {
                    match event {
                        tauri::WindowEvent::CloseRequested { api, .. } => {
                            api.prevent_close();
                            let _ = w_clone.emit("request-close", ());
                        }
                        tauri::WindowEvent::Resized(_) => {
                            if let Ok(true) = w_clone.is_minimized() {
                                let _ = w_clone.hide();
                            }
                        }
                        tauri::WindowEvent::Destroyed => {
                            // メインウィンドウ終了時にTraceroute等の他ウィンドウを連動して自動クローズ
                            for (label, win) in app_handle_clone.webview_windows() {
                                if label != "main" {
                                    let _ = win.close();
                                }
                            }
                        }
                        _ => {}
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            load_config,
            config_exists,
            save_config,
            load_parameters_config,
            parameters_config_exists,
            save_parameters_config,
            get_default_save_dir,
            save_stats_file,
            select_folder,
            open_folder,
            start_ping,
            stop_ping,
            is_pinging,
            exit_app,
            close_window,
            open_traceroute_window,
            start_traceroute,
            stop_traceroute,
            start_batch_traceroute,
            stop_batch_traceroute,
            save_traceroute_file
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use super::*;

    #[test]
    #[cfg(target_os = "macos")]
    fn test_resolve_save_dir_macos() {
        let dir_none = resolve_save_dir(None);
        assert!(dir_none.to_string_lossy().ends_with("Documents/result"));
        assert!(dir_none.exists());

        let dir_result = resolve_save_dir(Some("result"));
        assert_eq!(dir_none, dir_result);
        assert!(dir_result.exists());

        let dir_relative = resolve_save_dir(Some("./result"));
        assert_eq!(dir_none, dir_relative);
    }
}
