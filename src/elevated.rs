//! The admin helper: a second copy of SIGMA5 running with admin rights, for
//! the few controls Windows only allows admins to use (Lenovo's Legion modes
//! and GPU mode live in an admin-only WMI interface).
//!
//! The Power window starts it once (`sigma5.exe --power-helper <pipe>`, one
//! UAC prompt) and it stays until SIGMA5 exits. SIGMA5 owns the named pipe
//! (so only it, admins and SYSTEM can use it); the helper connects to it,
//! checks the pipe really belongs to this same sigma5.exe, then answers one
//! line at a time. It only knows a short list of commands, each value
//! checked, so it can't be used to run anything else:
//!
//! - `ping` → `ok`
//! - `lenovo` → `ok fan=2 igpu=0 cpu=54 gpu=41` (`-` for anything unsupported)
//! - `set fan 3`, `set igpu 1` → `ok`
//!
//! Errors come back as `err <message>`.

use std::io::{BufRead, BufReader, Write};
use std::sync::Mutex;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::core::{BSTR, PCWSTR};

// ---------------------------------------------------------------------------
// WMI.

pub struct Wmi {
    svc: windows::Win32::System::Wmi::IWbemServices,
}

impl Wmi {
    /// Connects to a WMI namespace such as `ROOT\WMI`. COM must be initialised.
    pub fn connect(namespace: &str) -> Result<Self, String> {
        use windows::Win32::System::Com::*;
        use windows::Win32::System::Wmi::{IWbemLocator, WbemLocator};
        unsafe {
            let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).map_err(|e| e.message())?;
            let svc = loc
                .ConnectServer(&BSTR::from(namespace), &BSTR::new(), &BSTR::new(), &BSTR::new(), 0, &BSTR::new(), None)
                .map_err(|e| e.message())?;
            // RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE.
            let _ = CoSetProxyBlanket(&svc, 10, 0, PCWSTR::null(), RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE);
            Ok(Self { svc })
        }
    }

    /// The object path of the first instance of `class`.
    fn instance(&self, class: &str) -> Result<BSTR, String> {
        use windows::Win32::System::Wmi::*;
        unsafe {
            let q = BSTR::from(format!("SELECT * FROM {class}"));
            let e = self.svc.ExecQuery(&BSTR::from("WQL"), &q, WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY, None).map_err(|e| e.message())?;
            let mut objs = [None];
            let mut n = 0u32;
            e.Next(WBEM_INFINITE, &mut objs, &mut n).ok().map_err(|e| e.message())?;
            let obj = objs[0].take().filter(|_| n == 1).ok_or_else(|| format!("{class} isn't on this PC"))?;
            let mut v = windows::Win32::System::Variant::VARIANT::default();
            obj.Get(windows::core::w!("__PATH"), 0, &mut v, None, None).map_err(|e| e.message())?;
            BSTR::try_from(&v).map_err(|e| e.message())
        }
    }

    /// Calls `method` on the first instance of `class`, with `arg` as its
    /// only input (whatever the parameter is called), and returns the output
    /// parameters.
    pub fn call(&self, class: &str, method: &str, arg: Option<i32>) -> Result<windows::Win32::System::Wmi::IWbemClassObject, String> {
        use windows::Win32::System::Wmi::*;
        let path = self.instance(class)?;
        let wmethod = crate::util::wide(method);
        unsafe {
            let input = match arg {
                Some(v) => {
                    let mut cls = None;
                    self.svc.GetObject(&BSTR::from(class), WBEM_GENERIC_FLAG_TYPE(0), None, Some(&mut cls), None).map_err(|e| e.message())?;
                    let cls = cls.ok_or("no class")?;
                    let (mut sig_in, mut sig_out) = (None, None);
                    cls.GetMethod(PCWSTR(wmethod.as_ptr()), 0, &mut sig_in, &mut sig_out).map_err(|e| e.message())?;
                    let sig = sig_in.ok_or_else(|| format!("{method} takes no input"))?;
                    let inst = sig.SpawnInstance(0).map_err(|e| e.message())?;
                    let name = first_property(&sig)?;
                    let wname = crate::util::wide(&name);
                    inst.Put(PCWSTR(wname.as_ptr()), 0, &windows::Win32::System::Variant::VARIANT::from(v), 0).map_err(|e| e.message())?;
                    Some(inst)
                }
                None => None,
            };
            let mut out = None;
            self.svc
                .ExecMethod(&path, &BSTR::from(method), WBEM_GENERIC_FLAG_TYPE(0), None, input.as_ref(), Some(&mut out), None)
                .map_err(|e| e.message())?;
            out.ok_or_else(|| format!("{method} returned nothing"))
        }
    }

    /// Calls a method and reads its `Data` output (or its only output).
    pub fn call_value(&self, class: &str, method: &str, arg: Option<i32>) -> Result<i32, String> {
        let out = self.call(class, method, arg)?;
        let name = ["Data", "data"].into_iter().find(|n| get_i32(&out, n).is_ok()).map(String::from).map_or_else(|| first_property(&out), Ok)?;
        get_i32(&out, &name)
    }
}

fn get_i32(obj: &windows::Win32::System::Wmi::IWbemClassObject, name: &str) -> Result<i32, String> {
    let w = crate::util::wide(name);
    let mut v = windows::Win32::System::Variant::VARIANT::default();
    unsafe {
        obj.Get(PCWSTR(w.as_ptr()), 0, &mut v, None, None).map_err(|e| e.message())?;
    }
    i32::try_from(&v).map_err(|e| e.message())
}

/// The first non-system property of a WMI object (a method's only parameter).
fn first_property(obj: &windows::Win32::System::Wmi::IWbemClassObject) -> Result<String, String> {
    use windows::Win32::System::Wmi::WBEM_FLAG_NONSYSTEM_ONLY;
    unsafe {
        obj.BeginEnumeration(WBEM_FLAG_NONSYSTEM_ONLY.0).map_err(|e| e.message())?;
        let mut name = BSTR::new();
        let r = obj.Next(0, &mut name, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        let _ = obj.EndEnumeration();
        r.map_err(|e| e.message())?;
        Ok(name.to_string())
    }
}

// ---------------------------------------------------------------------------
// Lenovo (runs in the helper).

const GAMEZONE: &str = "LENOVO_GAMEZONE_DATA";

/// Lenovo Legion state, as the helper reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lenovo {
    /// Legion mode: 1 Quiet, 2 Balanced, 3 Performance, 224 Extreme, 255 Custom.
    pub fan: Option<i32>,
    /// GPU mode: 0 hybrid, 1 integrated only, 2 automatic.
    pub igpu: Option<i32>,
    pub cpu_temp: Option<i32>,
    pub gpu_temp: Option<i32>,
}

impl Lenovo {
    fn line(&self) -> String {
        let f = |v: Option<i32>| v.map_or("-".to_string(), |v| v.to_string());
        format!("fan={} igpu={} cpu={} gpu={}", f(self.fan), f(self.igpu), f(self.cpu_temp), f(self.gpu_temp))
    }

    fn parse(line: &str) -> Self {
        let mut l = Lenovo::default();
        for part in line.split_whitespace() {
            let Some((k, v)) = part.split_once('=') else { continue };
            let v = v.parse().ok();
            match k {
                "fan" => l.fan = v,
                "igpu" => l.igpu = v,
                "cpu" => l.cpu_temp = v,
                "gpu" => l.gpu_temp = v,
                _ => {}
            }
        }
        l
    }
}

fn lenovo_state(w: &Wmi) -> Lenovo {
    let get = |m: &str| w.call_value(GAMEZONE, m, None).ok();
    let supported = |m: &str| get(m).is_some_and(|v| v != 0);
    Lenovo {
        fan: supported("IsSupportSmartFan").then(|| get("GetSmartFanMode")).flatten(),
        igpu: supported("IsSupportIGPUMode").then(|| get("GetIGPUModeStatus")).flatten(),
        cpu_temp: get("GetCPUTemp").filter(|&t| t > 0 && t < 120),
        gpu_temp: get("GetGPUTemp").filter(|&t| t > 0 && t < 120),
    }
}

/// Answers one request line.
fn handle(line: &str, wmi: &mut Option<Wmi>) -> String {
    let parts: Vec<&str> = line.split_whitespace().collect();
    let w = || -> Result<Wmi, String> { Wmi::connect("ROOT\\WMI") };
    if wmi.is_none() && parts.first() != Some(&"ping") {
        match w() {
            Ok(x) => *wmi = Some(x),
            Err(e) => return format!("err {e}"),
        }
    }
    let result: Result<String, String> = match parts.as_slice() {
        ["ping"] => Ok(String::new()),
        ["lenovo"] => Ok(lenovo_state(wmi.as_ref().unwrap()).line()),
        ["set", what, value] => {
            let v: i32 = value.parse().map_err(|_| "bad value".to_string()).unwrap_or(-1);
            let method = match (*what, v) {
                ("fan", 1 | 2 | 3 | 224 | 255) => Some("SetSmartFanMode"),
                ("igpu", 0..=2) => Some("SetIGPUModeStatus"),
                _ => None,
            };
            match method {
                Some(m) => wmi.as_ref().unwrap().call(GAMEZONE, m, Some(v)).map(|_| String::new()),
                None => Err(format!("not allowed: {line}")),
            }
        }
        _ => Err(format!("unknown command: {line}")),
    };
    match result {
        Ok(s) if s.is_empty() => "ok".into(),
        Ok(s) => format!("ok {s}"),
        Err(e) => format!("err {}", e.replace('\n', " ")),
    }
}

/// Serves requests until the other end closes the pipe.
fn serve(pipe: std::fs::File) {
    let mut out = pipe.try_clone().expect("pipe handle");
    let reader = BufReader::new(pipe);
    let mut wmi = None;
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let reply = handle(line.trim(), &mut wmi);
        if writeln!(out, "{reply}").and_then(|_| out.flush()).is_err() {
            break;
        }
    }
}

/// The helper process: `sigma5.exe --power-helper <pipe name>`.
pub fn helper_main(pipe_name: Option<&str>) {
    use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, OPEN_EXISTING};
    use windows::Win32::System::Com::*;
    let Some(name) = pipe_name.filter(|n| n.starts_with(r"\\.\pipe\SIGMA5.Power.")) else { return };
    unsafe {
        let _ = CoInitializeSecurity(None, -1, None, None, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE, None);
        let w = crate::util::wide(name);
        let Ok(h) = CreateFileW(PCWSTR(w.as_ptr()), (windows::Win32::Foundation::GENERIC_READ | windows::Win32::Foundation::GENERIC_WRITE).0, FILE_SHARE_NONE, None, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, None) else {
            return;
        };
        // Only serve the sigma5.exe that started us.
        if !server_is_us(h) {
            let _ = CloseHandle(h);
            return;
        }
        use std::os::windows::io::FromRawHandle;
        serve(std::fs::File::from_raw_handle(h.0 as _));
    }
}

/// Whether the process at the other end of the pipe is this same exe.
fn server_is_us(h: HANDLE) -> bool {
    use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    let mut pid = 0u32;
    unsafe {
        if GetNamedPipeServerProcessId(h, &mut pid).is_err() {
            return false;
        }
        let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(p);
        let theirs = std::path::PathBuf::from(String::from_utf16_lossy(&buf[..n as usize]));
        ok && std::env::current_exe().is_ok_and(|me| me.as_os_str().eq_ignore_ascii_case(theirs.as_os_str()))
    }
}

// ---------------------------------------------------------------------------
// The client side (SIGMA5 itself).

struct Conn {
    reader: BufReader<std::fs::File>,
    writer: std::fs::File,
}

static CONN: Mutex<Option<Conn>> = Mutex::new(None);

/// Whether the helper is running.
pub fn running() -> bool {
    CONN.lock().unwrap().is_some()
}

/// Sends one request and returns the reply after `ok` (blocks; use from a
/// worker thread). A broken connection is dropped, so `running` turns false.
pub fn request(line: &str) -> Result<String, String> {
    let mut guard = CONN.lock().unwrap();
    let conn = guard.as_mut().ok_or("The admin helper isn't running")?;
    let mut reply = String::new();
    let ok = writeln!(conn.writer, "{line}").and_then(|_| conn.writer.flush()).is_ok() && conn.reader.read_line(&mut reply).is_ok_and(|n| n > 0);
    if !ok {
        *guard = None;
        return Err("The admin helper stopped".into());
    }
    let reply = reply.trim_end();
    match reply.strip_prefix("ok") {
        Some(rest) => Ok(rest.trim().to_string()),
        None => Err(reply.strip_prefix("err ").unwrap_or(reply).to_string()),
    }
}

/// Lenovo state through the helper.
pub fn lenovo() -> Result<Lenovo, String> {
    request("lenovo").map(|s| Lenovo::parse(&s))
}

/// Starts the helper with admin rights (Windows asks first) and connects to
/// it. Blocks until the UAC prompt is answered: call from a worker thread.
pub fn start() -> Result<(), String> {
    if running() {
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let name = format!(r"\\.\pipe\SIGMA5.Power.{}.{:x}", std::process::id(), nonce());
    let (server, process) = launch(&exe, &name)?;
    let h = connect(server, process);
    unsafe {
        let _ = CloseHandle(process);
    }
    let file = h?;
    let conn = Conn { writer: file.try_clone().map_err(|e| e.to_string())?, reader: BufReader::new(file) };
    *CONN.lock().unwrap() = Some(conn);
    request("ping").map(|_| ())
}

/// Hard to guess, so other programs can't squat on the pipe name.
fn nonce() -> u64 {
    let mut b = [0u8; 8];
    unsafe {
        let _ = windows::Win32::Security::Cryptography::BCryptGenRandom(None, &mut b, windows::Win32::Security::Cryptography::BCRYPT_USE_SYSTEM_PREFERRED_RNG);
    }
    u64::from_le_bytes(b) ^ crate::util::now_unix()
}

/// Creates the pipe and starts the elevated helper on it.
fn launch(exe: &std::path::Path, name: &str) -> Result<(HANDLE, HANDLE), String> {
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
    use windows::Win32::System::Pipes::*;
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
    let wname = crate::util::wide(name);
    let server = unsafe {
        CreateNamedPipeW(
            PCWSTR(wname.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            0,
            None,
        )
    };
    if server.is_invalid() {
        return Err("Couldn't create the helper's pipe".into());
    }
    let file = crate::util::wide(&exe.to_string_lossy());
    let params = crate::util::wide(&format!("--power-helper {name}"));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: windows::core::w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: windows::Win32::UI::WindowsAndMessaging::SW_HIDE.0,
        ..Default::default()
    };
    if unsafe { ShellExecuteExW(&mut info) }.is_err() || info.hProcess.is_invalid() {
        unsafe {
            let _ = CloseHandle(server);
        }
        return Err("Admin rights weren't given".into());
    }
    Ok((server, info.hProcess))
}

/// Waits (up to 15 s) for the helper to connect, then makes the pipe blocking.
fn connect(server: HANDLE, process: HANDLE) -> Result<std::fs::File, String> {
    use windows::Win32::Foundation::{ERROR_PIPE_CONNECTED, WAIT_TIMEOUT};
    use windows::Win32::System::Pipes::*;
    use windows::Win32::System::Threading::WaitForSingleObject;
    let t0 = std::time::Instant::now();
    loop {
        match unsafe { ConnectNamedPipe(server, None) } {
            Ok(()) => break,
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => break,
            Err(_) => {}
        }
        let alive = unsafe { WaitForSingleObject(process, 0) } == WAIT_TIMEOUT;
        if !alive || t0.elapsed() > std::time::Duration::from_secs(15) {
            unsafe {
                let _ = CloseHandle(server);
            }
            return Err("The admin helper didn't start".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    let mode = PIPE_READMODE_BYTE | PIPE_WAIT;
    unsafe {
        let _ = SetNamedPipeHandleState(server, Some(&mode), None, None);
        use std::os::windows::io::FromRawHandle;
        Ok(std::fs::File::from_raw_handle(server.0 as _))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenovo_lines_round_trip() {
        let l = Lenovo { fan: Some(3), igpu: None, cpu_temp: Some(54), gpu_temp: Some(41) };
        assert_eq!(l.line(), "fan=3 igpu=- cpu=54 gpu=41");
        assert_eq!(Lenovo::parse(&l.line()), l);
    }

    #[test]
    fn helper_refuses_anything_else() {
        let mut none = None;
        assert_eq!(handle("ping", &mut none), "ok");
        for bad in ["set fan 9", "set igpu 7", "set brightness 1", "run cmd.exe", "set fan abc"] {
            assert!(handle(bad, &mut none).starts_with("err"), "{bad}");
        }
    }

    /// The WMI plumbing, on a class any user can read.
    #[test]
    fn wmi_calls_a_method() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let w = Wmi::connect("ROOT\\CIMV2").unwrap();
        let out = w.call("Win32_OperatingSystem", "GetOwner", None);
        // Win32_OperatingSystem has no GetOwner: the call itself must fail cleanly.
        assert!(out.is_err());
        let v = w.call_value("Win32_Process", "GetOwner", None);
        assert!(v.is_ok(), "{v:?}");
    }

    /// The pipe protocol end to end, with the helper's loop on a thread
    /// (not elevated, so Lenovo calls come back as errors).
    #[test]
    fn pipe_protocol() {
        use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, OPEN_EXISTING};
        use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
        use windows::Win32::System::Pipes::*;
        let name = format!(r"\\.\pipe\SIGMA5.Power.test.{:x}", nonce());
        let w = crate::util::wide(&name);
        let server = unsafe {
            CreateNamedPipeW(PCWSTR(w.as_ptr()), PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS, 1, 4096, 4096, 0, None)
        };
        assert!(!server.is_invalid());
        let n2 = name.clone();
        let helper = std::thread::spawn(move || unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            let w = crate::util::wide(&n2);
            let access = (windows::Win32::Foundation::GENERIC_READ | windows::Win32::Foundation::GENERIC_WRITE).0;
            let h = CreateFileW(PCWSTR(w.as_ptr()), access, FILE_SHARE_NONE, None, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, None).unwrap();
            assert!(server_is_us(h), "the pipe belongs to this exe");
            use std::os::windows::io::FromRawHandle;
            serve(std::fs::File::from_raw_handle(h.0 as _));
        });
        let me = unsafe { windows::Win32::System::Threading::OpenProcess(windows::Win32::System::Threading::PROCESS_SYNCHRONIZE, false, std::process::id()).unwrap() };
        let file = connect(server, me).unwrap();
        *CONN.lock().unwrap() = Some(Conn { writer: file.try_clone().unwrap(), reader: BufReader::new(file) });
        assert_eq!(request("ping"), Ok(String::new()));
        assert!(request("bogus").is_err());
        // Not elevated (or not a Lenovo): an error, never a hang.
        let l = request("lenovo");
        println!("lenovo without admin: {l:?}");
        *CONN.lock().unwrap() = None; // closes the pipe, so the helper exits
        helper.join().unwrap();
    }
}
