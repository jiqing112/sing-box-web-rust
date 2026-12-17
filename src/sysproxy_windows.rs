// Windows 系统代理实现：写注册表 Internet Settings + 广播刷新。
//
// 关键点——面板以 SYSTEM 计划任务运行时（本项目主用场景），HKCU 指向 SYSTEM
// 自己的 hive，直接写对登录用户完全无效。因此定位目标 hive 的顺序：
//   1) WTSGetActiveConsoleSessionId → WTSQueryUserToken → ImpersonateLoggedOnUser
//      → RegOpenCurrentUser（拿到真实交互用户 HKU\<SID> 的句柄，模拟期间打开的
//      句柄在还原身份后依然有效），写入动作记日志到具体用户；
//   2) 没有交互会话 / 非管理员拿不到用户令牌（普通用户面板 = 面板自身就是
//      登录用户）→ 兜底直写 HKCU。
// 写完广播 InternetSetOption(SETTINGS_CHANGED + REFRESH)，浏览器免重启生效。

use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Networking::WinInet::{
    InternetSetOptionW, INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED,
};
use windows_sys::Win32::Security::{ImpersonateLoggedOnUser, RevertToSelf};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegOpenCurrentUser, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_SZ,
};
use windows_sys::Win32::System::RemoteDesktop::{
    WTSEnumerateSessionsW, WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW,
    WTSQueryUserToken,
    WTSDomainName, WTSUserName, WTSActive, WTS_INFO_CLASS, WTS_SESSION_INFOW,
};

const INTERNET_SETTINGS: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings";
// WTS_CURRENT_SERVER_HANDLE = NULL（本机 WTS 服务）
const WTS_CURRENT_SERVER: HANDLE = 0;

#[derive(Clone, Debug)]
pub struct Status {
    pub enabled: bool,
    pub server: String,
}

/// 读取目标 hive 当前的系统代理状态（打开 hive 失败时返回未启用兜底）。
pub fn status(_data_dir: &Path) -> Status {
    let Ok((hk, _)) = open_hive() else {
        return Status {
            enabled: false,
            server: String::new(),
        };
    };
    // 注意：先打开 Internet Settings 子键再查询（hive 根下没有这些值）
    let st = match key_path(hk) {
        Err(_) => Status {
            enabled: false,
            server: String::new(),
        },
        Ok(key) => {
            let st = Status {
                enabled: query_dword(key, "ProxyEnable").unwrap_or(0) == 1,
                server: query_sz(key, "ProxyServer").unwrap_or_default(),
            };
            unsafe {
                RegCloseKey(key);
            }
            st
        }
    };
    unsafe {
        RegCloseKey(hk);
    }
    st
}

/// 开/关系统代理。mixed_port 为代理指向端口（跟随面板设置）。
/// data_dir 用于保存「开启前的原始值」，关闭时尽量还原。
pub fn set_enabled(on: bool, mixed_port: u16, data_dir: &Path) -> Result<(), String> {
    let (hk, who) = open_hive()?;
    let r = do_set(hk, on, mixed_port, data_dir);
    unsafe {
        RegCloseKey(hk);
    }
    r?;
    broadcast();
    eprintln!(
        "系统代理: 已{}（写入 {} 的 Internet Settings，代理指向 127.0.0.1:{mixed_port}）",
        if on { "开启" } else { "关闭" },
        who
    );
    Ok(())
}

// ------------------------------------------------------------ hive 定位

/// 打开应写入的 hive。返回 (句柄, 日志用的人类可读归属描述)。
/// 候选会话：console 优先，其次所有 WTSActive 会话（RDP 场景）——
/// console 会话可能存在但没有登录用户（实测 RDP 机器上 console=3 为空壳），
/// 所以逐个候选尝试 WTSQueryUserToken，谁成功用谁。
fn open_hive() -> Result<(HKEY, String), String> {
    unsafe {
        let mut candidates: Vec<u32> = Vec::new();
        let console = WTSGetActiveConsoleSessionId();
        if console != 0 {
            candidates.push(console);
        }
        if let Ok(more) = enumerate_active_sessions() {
            for id in more {
                if !candidates.contains(&id) {
                    candidates.push(id);
                }
            }
        }
        for session in candidates {
            let mut token: HANDLE = 0;
            if WTSQueryUserToken(session, &mut token) == 0 {
                continue;
            }
            let who = session_user(session);
            if ImpersonateLoggedOnUser(token) != 0 {
                let mut hk: HKEY = 0;
                let r = RegOpenCurrentUser(KEY_QUERY_VALUE | KEY_SET_VALUE, &mut hk);
                RevertToSelf();
                CloseHandle(token);
                if r == 0 {
                    return Ok((hk, who));
                }
            } else {
                CloseHandle(token);
            }
        }
        // 兜底：面板自身账户（普通用户面板时即真实登录用户）
        Ok((HKEY_CURRENT_USER, "面板自身账户（HKCU）".into()))
    }
}

/// 枚举所有 WTSActive 会话（console 无登录用户时覆盖 RDP 会话）。
fn enumerate_active_sessions() -> Result<Vec<u32>, ()> {
    unsafe {
        let mut ptr: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
        let mut count: u32 = 0;
        if WTSEnumerateSessionsW(
            WTS_CURRENT_SERVER,
            0,
            1,
            &mut ptr as *mut *mut WTS_SESSION_INFOW,
            &mut count,
        ) == 0
        {
            return Err(());
        }
        let mut found = Vec::new();
        for i in 0..count as usize {
            let si = ptr.add(i).read();
            if si.State == WTSActive && si.SessionId != 0 {
                found.push(si.SessionId);
            }
        }
        WTSFreeMemory(ptr as *mut core::ffi::c_void);
        Ok(found)
    }
}

fn session_user(session: u32) -> String {
    unsafe {
        let mut name = String::new();
        for class in [WTSDomainName, WTSUserName] {
            let mut buf: *mut u16 = std::ptr::null_mut();
            let mut len: u32 = 0;
            if WTSQuerySessionInformationW(
                WTS_CURRENT_SERVER,
                session,
                class as WTS_INFO_CLASS,
                &mut buf,
                &mut len,
            ) != 0
                && !buf.is_null()
            {
                let s = pwstr_to_string(buf);
                WTSFreeMemory(buf as *mut core::ffi::c_void);
                if !s.is_empty() {
                    if !name.is_empty() {
                        name.push('\\');
                    }
                    name.push_str(&s);
                }
            }
        }
        if name.is_empty() {
            format!("会话 {session}（用户名查询失败）")
        } else {
            format!("用户 {name}（会话 {session}）")
        }
    }
}

unsafe fn pwstr_to_string(p: *const u16) -> String {
    let mut len = 0usize;
    while *p.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
}

// ------------------------------------------------------------ 注册表读写

fn key_path(hk: HKEY) -> Result<HKEY, String> {
    let wide: Vec<u16> = INTERNET_SETTINGS.encode_utf16().chain(Some(0)).collect();
    let mut key: HKEY = 0;
    let r = unsafe { RegOpenKeyExW(hk, wide.as_ptr(), 0, KEY_QUERY_VALUE | KEY_SET_VALUE, &mut key) };
    if r != 0 {
        return Err(format!("打开 Internet Settings 失败 (winerror {r})"));
    }
    Ok(key)
}

fn query_sz(hk: HKEY, name: &str) -> Option<String> {
    unsafe {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let mut ty: u32 = 0;
        let mut len: u32 = 0;
        if RegQueryValueExW(hk, wide.as_ptr(), std::ptr::null(), &mut ty, std::ptr::null_mut(), &mut len) != 0
            || len == 0
        {
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        if RegQueryValueExW(hk, wide.as_ptr(), std::ptr::null(), &mut ty, buf.as_mut_ptr(), &mut len) != 0 {
            return None;
        }
        if ty != REG_SZ {
            return None;
        }
        let u16s: Vec<u16> = buf[..len as usize]
            .chunks_exact(2)
            .take_while(|c| *c != [0, 0])
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Some(String::from_utf16_lossy(&u16s))
    }
}

fn query_dword(hk: HKEY, name: &str) -> Option<u32> {
    unsafe {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let mut ty: u32 = 0;
        let mut v: u32 = 0;
        let mut len: u32 = 4;
        if RegQueryValueExW(hk, wide.as_ptr(), std::ptr::null(), &mut ty, (&mut v) as *mut u32 as *mut u8, &mut len) != 0
            || ty != REG_DWORD
        {
            return None;
        }
        Some(v)
    }
}

fn set_sz(hk: HKEY, name: &str, val: &str) -> Result<(), String> {
    unsafe {
        let n: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let v: Vec<u16> = val.encode_utf16().chain(Some(0)).collect();
        let r = RegSetValueExW(
            hk,
            n.as_ptr(),
            0,
            REG_SZ,
            v.as_ptr() as *const u8,
            (v.len() * 2) as u32,
        );
        if r != 0 {
            return Err(format!("写入注册表 {name} 失败 (winerror {r})"));
        }
    }
    Ok(())
}

fn set_dword(hk: HKEY, name: &str, val: u32) -> Result<(), String> {
    unsafe {
        let n: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let v = val.to_ne_bytes();
        let r = RegSetValueExW(hk, n.as_ptr(), 0, REG_DWORD, v.as_ptr(), 4);
        if r != 0 {
            return Err(format!("写入注册表 {name} 失败 (winerror {r})"));
        }
    }
    Ok(())
}

// ------------------------------------------------------------ 开关逻辑

/// 注册表里当前生效的三项系统代理设置。
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq)]
struct RegState {
    enable: u32,
    server: String,
    #[serde(rename = "override")]
    override_list: String,
}

/// 系统代理备份：同时记录「开启前的原始值」与「本面板写入的值」。
/// 只有当前注册表仍与本面板写入值一致时，才认为代理仍归本面板所有，
/// 还原时才不会覆盖用户或其它客户端后来改过的设置（吸取 Clash-Lite 的做法）。
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug)]
struct SavedState {
    // 开启前的原始值（关闭时还原）
    enable: u32,
    server: String,
    #[serde(rename = "override")]
    override_list: String,
    // 本面板写入的值（旧版状态文件缺省为空，按旧逻辑兼容）
    #[serde(default)]
    written_server: String,
    #[serde(default)]
    written_override: String,
    #[serde(default)]
    port: u16,
}

fn state_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("sysproxy-state.json")
}

fn read_saved(path: &Path) -> Option<SavedState> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<SavedState>(&b).ok())
}

/// 备份文件原子写入：先写临时文件再 rename，避免断电/崩溃留下半截 JSON。
fn save_state(data_dir: &Path, saved: &SavedState) -> Result<(), String> {
    let path = state_path(data_dir);
    let tmp = data_dir.join("sysproxy-state.json.tmp");
    let bytes = serde_json::to_vec(saved).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入系统代理状态文件失败: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("写入系统代理状态文件失败: {e}")
    })
}

fn before_state(saved: &SavedState) -> RegState {
    RegState {
        enable: saved.enable,
        server: saved.server.clone(),
        override_list: saved.override_list.clone(),
    }
}

/// 本面板上次写入的值。旧版状态文件没有 written_* 字段：
/// 仅按「代理指向 127.0.0.1:<fallback_port> 且开关为开」近似匹配，
/// 且不比较绕过列表（旧版未记录写入后的绕过列表）。
fn written_state(saved: &SavedState, fallback_port: u16) -> RegState {
    if saved.written_server.is_empty() {
        RegState {
            enable: 1,
            server: format!("127.0.0.1:{fallback_port}"),
            override_list: String::new(),
        }
    } else {
        RegState {
            enable: 1,
            server: saved.written_server.clone(),
            override_list: saved.written_override.clone(),
        }
    }
}

/// 当前设置是否仍等于本面板写入的值。
fn matches_ours(cur: &RegState, saved: &SavedState, fallback_port: u16) -> bool {
    let w = written_state(saved, fallback_port);
    cur.enable == 1
        && cur.server == w.server
        && (w.override_list.is_empty() || cur.override_list == w.override_list)
}

/// 追加绕过列表：保留用户原有项，仅补齐 localhost/127.0.0.1/<local>。
fn build_override(cur: &str) -> String {
    if cur.contains("<local>") {
        cur.to_string()
    } else if cur.trim().is_empty() {
        "localhost;127.0.0.1;<local>".to_string()
    } else {
        format!("{cur};localhost;127.0.0.1;<local>")
    }
}

fn read_state(key: HKEY) -> RegState {
    RegState {
        enable: query_dword(key, "ProxyEnable").unwrap_or(0),
        server: query_sz(key, "ProxyServer").unwrap_or_default(),
        override_list: query_sz(key, "ProxyOverride").unwrap_or_default(),
    }
}

fn write_state(key: HKEY, st: &RegState) -> Result<(), String> {
    set_dword(key, "ProxyEnable", st.enable)?;
    set_sz(key, "ProxyServer", &st.server)?;
    set_sz(key, "ProxyOverride", &st.override_list)?;
    Ok(())
}

fn do_set(hk: HKEY, on: bool, mixed_port: u16, data_dir: &Path) -> Result<(), String> {
    let key = key_path(hk)?;
    let r = apply_set(key, on, mixed_port, data_dir);
    unsafe {
        RegCloseKey(key);
    }
    r
}

fn apply_set(key: HKEY, on: bool, mixed_port: u16, data_dir: &Path) -> Result<(), String> {
    let path = state_path(data_dir);
    let cur = read_state(key);
    if on {
        let ours_server = format!("127.0.0.1:{mixed_port}");
        if let Some(mut old) = read_saved(&path) {
            if !matches_ours(&cur, &old, mixed_port) {
                // 上次备份还没处理完（异常退出遗留，或设置被外部改过）：
                // 绝不覆盖原始备份，等启动恢复/手动关闭先处理掉。
                return Err(
                    "检测到未处理完的系统代理备份，已暂停接管；请先关闭系统代理或重启面板恢复原设置"
                        .into(),
                );
            }
            if old.written_server == ours_server && cur.server == ours_server {
                // 已经由本面板指向同一端口：幂等成功，不覆盖原始备份
                return Ok(());
            }
            // 混合端口变了：保留原始备份，只把写入目标更新为新端口
            let new_override = build_override(&cur.override_list);
            old.written_server = ours_server.clone();
            old.written_override = new_override.clone();
            old.port = mixed_port;
            let target = RegState {
                enable: 1,
                server: ours_server,
                override_list: new_override,
            };
            if let Err(e) = save_state(data_dir, &old) {
                return Err(e);
            }
            if let Err(e) = write_state(key, &target) {
                let _ = write_state(key, &before_state(&old));
                let _ = std::fs::remove_file(&path);
                return Err(e);
            }
            if !matches_ours(&read_state(key), &old, mixed_port) {
                let _ = write_state(key, &before_state(&old));
                let _ = std::fs::remove_file(&path);
                return Err("系统代理设置未生效".into());
            }
            return Ok(());
        }

        // 当前已指向本面板目标端口，但不是本面板开启的（如遗留设置）：不抢，也不覆盖
        if cur.enable == 1 && cur.server == ours_server {
            return Err("该代理地址已被系统代理设置占用，请先检查系统代理".into());
        }
        let new_override = build_override(&cur.override_list);
        let saved = SavedState {
            enable: cur.enable,
            server: cur.server.clone(),
            override_list: cur.override_list.clone(),
            written_server: ours_server.clone(),
            written_override: new_override.clone(),
            port: mixed_port,
        };
        // 先落盘备份再改注册表：中途崩溃时下次启动还能恢复
        save_state(data_dir, &saved)?;
        let target = RegState {
            enable: 1,
            server: ours_server,
            override_list: new_override,
        };
        let write_res = write_state(key, &target).and_then(|_| {
            if matches_ours(&read_state(key), &saved, mixed_port) {
                Ok(())
            } else {
                Err("系统代理设置未生效".to_string())
            }
        });
        if let Err(e) = write_res {
            let _ = write_state(key, &before_state(&saved));
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        Ok(())
    } else {
        // 还原开启前原值；无状态文件（非本面板开启）则仅关掉开关
        match read_saved(&path) {
            Some(saved) => {
                let before = before_state(&saved);
                if matches_ours(&cur, &saved, mixed_port) {
                    write_state(key, &before)?;
                    if read_state(key) != before {
                        return Err("系统代理恢复失败，请重试或检查 Windows 代理设置".into());
                    }
                    let _ = std::fs::remove_file(&path);
                    Ok(())
                } else if cur == before {
                    // 已经回到开启前状态（例如用户手动改回）：只清理备份
                    let _ = std::fs::remove_file(&path);
                    Ok(())
                } else {
                    // 代理已被其他程序修改：保留外部设置，只作废旧备份
                    let _ = std::fs::remove_file(&path);
                    Err("系统代理已被其他程序修改，已保留外部设置".into())
                }
            }
            None => set_dword(key, "ProxyEnable", 0),
        }
    }
}

// ------------------------------------------------------------ 崩溃恢复

enum PortState {
    /// 端口可绑定：没有服务在监听
    Free,
    /// 端口被占用且能连上：有其它服务在应答
    OtherLive,
    /// 无法确认（权限/异常）
    Unknown,
}

fn port_state(port: u16) -> PortState {
    if port == 0 {
        return PortState::Unknown;
    }
    match std::net::TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => {
            drop(l);
            PortState::Free
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            match std::net::TcpStream::connect_timeout(
                &(std::net::Ipv4Addr::LOCALHOST, port).into(),
                std::time::Duration::from_millis(150),
            ) {
                Ok(_) => PortState::OtherLive,
                Err(_) => PortState::Unknown,
            }
        }
        Err(_) => PortState::Unknown,
    }
}

/// 启动时检查上次异常退出（强杀/断电）遗留的系统代理备份：
/// 若当前代理仍是本面板写入的值，且原端口没有其它服务在应答，则还原原始设置；
/// 若设置已被外部修改，则保留外部设置并清理过期备份。
/// 必须在孤儿内核清扫之后、自动启动核心之前调用。
pub fn recover_startup(data_dir: &Path) {
    let path = state_path(data_dir);
    let Ok(data) = std::fs::read(&path) else { return };
    let Ok(saved) = serde_json::from_slice::<SavedState>(&data) else {
        eprintln!("系统代理恢复: 备份文件损坏，已保留待人工检查");
        return;
    };
    let Ok((hk, _who)) = open_hive() else {
        eprintln!("系统代理恢复: 无法打开目标用户注册表，已保留备份");
        return;
    };
    let res = match key_path(hk) {
        Ok(key) => {
            let r = recover_inner(key, &saved, &path);
            unsafe {
                RegCloseKey(key);
            }
            r
        }
        Err(e) => Err(e),
    };
    unsafe {
        RegCloseKey(hk);
    }
    match res {
        Ok(msg) if !msg.is_empty() => eprintln!("系统代理恢复: {msg}"),
        Ok(_) => {}
        Err(e) => eprintln!("系统代理恢复: {e}"),
    }
}

fn recover_inner(key: HKEY, saved: &SavedState, path: &Path) -> Result<String, String> {
    let cur = read_state(key);
    let legacy = saved.written_server.is_empty();
    let port = if !legacy {
        if saved.port != 0 {
            saved.port
        } else {
            saved
                .written_server
                .strip_prefix("127.0.0.1:")
                .and_then(|p| p.parse::<u16>().ok())
                .unwrap_or(0)
        }
    } else {
        cur.server
            .strip_prefix("127.0.0.1:")
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(0)
    };
    let ours = if legacy {
        // 旧版备份未记录写入值：当前开启且指向本机回环端口即视为本面板写入
        cur.enable == 1 && port != 0
    } else {
        matches_ours(&cur, saved, port)
    };
    if ours {
        match port_state(port) {
            PortState::Free => {
                let before = before_state(saved);
                write_state(key, &before)?;
                if read_state(key) != before {
                    return Err("系统代理恢复失败，请重试或检查 Windows 代理设置".into());
                }
                let _ = std::fs::remove_file(path);
                Ok("已还原上次异常退出遗留的系统代理设置".to_string())
            }
            PortState::OtherLive => {
                let _ = std::fs::remove_file(path);
                Ok(format!("端口 {port} 已有其它服务在监听，已保留当前代理设置"))
            }
            PortState::Unknown => {
                Err("无法确认原代理端口状态，已保留备份待下次启动再试".into())
            }
        }
    } else if cur == before_state(saved) {
        let _ = std::fs::remove_file(path);
        Ok(String::new())
    } else {
        let _ = std::fs::remove_file(path);
        Ok("系统代理已被其它程序修改，已保留外部设置".to_string())
    }
}

/// 广播刷新：WinInet 层即时感知，浏览器免重启生效。
fn broadcast() {
    unsafe {
        InternetSetOptionW(std::ptr::null(), INTERNET_OPTION_SETTINGS_CHANGED, std::ptr::null(), 0);
        InternetSetOptionW(std::ptr::null(), INTERNET_OPTION_REFRESH, std::ptr::null(), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(before: RegState, written: RegState, port: u16) -> SavedState {
        SavedState {
            enable: before.enable,
            server: before.server,
            override_list: before.override_list,
            written_server: written.server,
            written_override: written.override_list,
            port,
        }
    }

    #[test]
    fn matches_only_exact_written_state() {
        let before = RegState {
            enable: 0,
            server: String::new(),
            override_list: String::new(),
        };
        let written = RegState {
            enable: 1,
            server: "127.0.0.1:7890".into(),
            override_list: "localhost;127.0.0.1;<local>".into(),
        };
        let s = saved(before, written.clone(), 7890);
        assert!(matches_ours(&written, &s, 7890));
        // 用户改了代理服务器
        let mut changed = written.clone();
        changed.server = "127.0.0.1:8080".into();
        assert!(!matches_ours(&changed, &s, 7890));
        // 用户改了绕过列表
        let mut changed = written.clone();
        changed.override_list = "localhost".into();
        assert!(!matches_ours(&changed, &s, 7890));
        // 开关被关掉
        let mut changed = written.clone();
        changed.enable = 0;
        assert!(!matches_ours(&changed, &s, 7890));
    }

    #[test]
    fn legacy_backup_matches_by_fallback_port() {
        let before = RegState {
            enable: 1,
            server: "10.0.0.1:3128".into(),
            override_list: "corp".into(),
        };
        let mut s = saved(before, RegState::default(), 0);
        s.written_server.clear();
        s.written_override.clear();
        let cur = RegState {
            enable: 1,
            server: "127.0.0.1:7890".into(),
            override_list: "anything".into(),
        };
        assert!(matches_ours(&cur, &s, 7890));
        assert!(!matches_ours(&cur, &s, 7891));
    }

    #[test]
    fn build_override_appends_once_and_preserves_user_entries() {
        assert_eq!(build_override(""), "localhost;127.0.0.1;<local>");
        assert_eq!(
            build_override("corp.local;10.*"),
            "corp.local;10.*;localhost;127.0.0.1;<local>"
        );
        let already = "localhost;127.*;[::1];<local>";
        assert_eq!(build_override(already), already);
    }

    #[test]
    fn saved_state_serde_roundtrip_and_legacy_compat() {
        let s = SavedState {
            enable: 1,
            server: "10.0.0.1:3128".into(),
            override_list: "corp".into(),
            written_server: "127.0.0.1:7890".into(),
            written_override: "localhost;127.0.0.1;<local>".into(),
            port: 7890,
        };
        let text = serde_json::to_string(&s).unwrap();
        let back: SavedState = serde_json::from_str(&text).unwrap();
        assert_eq!(back.written_server, "127.0.0.1:7890");
        assert_eq!(back.port, 7890);
        // 旧版状态文件没有 written_* / port 字段也能读
        let legacy: SavedState =
            serde_json::from_str(r#"{"enable":0,"server":"","override":""}"#).unwrap();
        assert!(legacy.written_server.is_empty());
        assert_eq!(legacy.port, 0);
    }
}
