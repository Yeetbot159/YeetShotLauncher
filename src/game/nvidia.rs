//! NVIDIA's Windows driver reads shader-cache capacity from its global DRS profile.
//! Linux builds let Longshot choose its own per-process cache size.
use anyhow::Result;
use std::ffi::OsString;

/// What a small cache is raised to: current drivers' Driver Default.
#[cfg(any(windows, test))]
const TARGET_MB: u32 = 16384;

#[cfg(any(windows, test))]
fn needs_room(mb: &u32) -> bool {
    (1..4096).contains(mb)
}

/// The least Driver Default holds on this driver (`version` is 62101 for 621.01). NVIDIA's NVAPI headers give
/// PS_SHADERDISKCACHE_MAX_SIZE_DEFAULT as 4 GB from R530, 8 GB from R570, 12 GB from R580 and 16 GB from R590,
/// so none of those needs room. Older drivers are taken to hold 1 GB. Unknown without a version.
#[cfg(any(windows, test))]
fn driver_default_mb(version: Option<u32>) -> Option<u32> {
    version.map(|v| if v >= 53000 { 4096 } else { 1024 })
}

/// A setting as the global profile holds it.
#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
enum Value {
    Set(u32),
    /// Not in the profile, and the driver knows the setting.
    Default,
    Unknown,
}

/// What the driver says about its shader cache.
#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
pub(super) struct Reading {
    version: Option<u32>,
    enabled: Value,
    size: Value,
}

#[cfg(any(windows, test))]
impl Reading {
    /// The enabled cache's size in MB, `None` when it is off or not known. On Driver Default this is
    /// [`driver_default_mb`]'s floor, not a size the driver reported.
    fn capacity(&self) -> Option<u32> {
        let on = match self.enabled {
            Value::Set(v) => v != 0,
            Value::Default => true,
            Value::Unknown => false,
        };
        let mb = match self.size {
            Value::Set(mb) => Some(mb),
            Value::Default => driver_default_mb(self.version),
            Value::Unknown => None,
        };
        mb.filter(|_| on)
    }

    /// The size to raise, when the cache is too small to keep Longshot's shaders.
    pub(super) fn low(&self) -> Option<u32> {
        self.capacity().filter(needs_room)
    }

    pub(super) fn confirms_raise(&self, saved: bool) -> bool {
        saved && self.capacity() == Some(TARGET_MB)
    }

    /// What Settings says after a raise was asked for.
    fn notice(&self, saved: bool) -> String {
        if self.confirms_raise(saved) {
            return "NVIDIA’s global shader cache is now 16 GB.".to_owned();
        }
        match (self.size, self.capacity()) {
            (_, Some(mb)) if needs_room(&mb) => {
                format!("NVIDIA’s driver still reports a {mb} MB shader cache.")
            }
            (Value::Default, Some(_)) => {
                "NVIDIA’s shader cache is on Driver Default, so it was left as it is.".to_owned()
            }
            (_, Some(0 | u32::MAX) | None) => {
                "NVIDIA’s driver no longer reports a limited shader cache.".to_owned()
            }
            (_, Some(mb)) => format!("NVIDIA’s driver reports a {mb} MB shader cache."),
        }
    }
}

/// For the build log.
#[cfg(any(windows, test))]
impl std::fmt::Display for Reading {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.version {
            Some(v) => write!(f, "driver {}.{:02}", v / 100, v % 100)?,
            None => write!(f, "driver version not known")?,
        }
        match self.enabled {
            Value::Set(0) => write!(f, ", cache off")?,
            Value::Set(_) | Value::Default => write!(f, ", cache on")?,
            Value::Unknown => write!(f, ", cache setting not known")?,
        }
        match self.size {
            Value::Set(u32::MAX) => write!(f, ", size Unlimited"),
            Value::Set(mb) => write!(f, ", size set to {mb} MB"),
            Value::Default => write!(f, ", size on Driver Default"),
            Value::Unknown => write!(f, ", size not known"),
        }
    }
}

pub fn handle_nvidia_cache_argument(args: &[OsString]) -> Result<bool> {
    if args != [OsString::from("--raise-nvidia-shader-cache")] {
        return Ok(false);
    }
    #[cfg(windows)]
    {
        windows::run_helper()?;
        Ok(true)
    }
    #[cfg(not(windows))]
    {
        anyhow::bail!("This driver setting is available on Windows.")
    }
}

#[cfg(windows)]
pub(super) mod windows {
    use super::{Reading, TARGET_MB, Value};
    use anyhow::{Context as _, Result, ensure};
    use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
    use slint::ComponentHandle;
    use std::{ffi::c_void, ptr};

    type Handle = *mut c_void;
    type Query = unsafe extern "C" fn(u32) -> Handle;
    type Init = unsafe extern "C" fn() -> i32;
    type Open = unsafe extern "C" fn(*mut Handle) -> i32;
    type SessionOp = unsafe extern "C" fn(Handle) -> i32;
    type Global = unsafe extern "C" fn(Handle, *mut Handle) -> i32;
    type Get = unsafe extern "C" fn(Handle, Handle, u32, *mut Setting) -> i32;
    type Set = unsafe extern "C" fn(Handle, Handle, *mut Setting) -> i32;
    type Name = unsafe extern "C" fn(u32, *mut u16) -> i32;
    type Version = unsafe extern "C" fn(*mut u32, *mut [u8; 64]) -> i32;

    const CACHE_ENABLED: u32 = 0x00198fff;
    const CACHE_SIZE: u32 = 0x00ac8497;
    const NO_SETTING: i32 = -160;
    const NEEDS_ADMIN: i32 = -137;

    // NVDRS_SETTING_V1 has 4-byte alignment and two 4100-byte value unions.
    // All offsets are DWORD indices into the published NVIDIA ABI.
    #[repr(transparent)]
    struct Setting([u32; 12320 / 4]);
    impl Setting {
        const ID: usize = 4100 / 4;
        const CURRENT: usize = 8220 / 4;
        fn new() -> Self {
            let mut s = Self([0; 3080]);
            s.0[0] = (1 << 16) | std::mem::size_of::<Self>() as u32;
            s
        }
    }

    struct Driver {
        _library: Library,
        unload: Init,
        open: Open,
        destroy: SessionOp,
        load: SessionOp,
        save: SessionOp,
        global: Global,
        get: Get,
        set: Set,
        name: Name,
        version: Option<Version>,
    }
    impl Driver {
        fn load() -> Option<Self> {
            // Load only the driver from System32. QueryInterface returns the C function with
            // each ID's published NVAPI signature (nvapi_interface.h). Driver owns the DLL.
            unsafe {
                let lib =
                    Library::load_with_flags("nvapi64.dll", LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
                let query: Query = *lib.get::<Query>(b"nvapi_QueryInterface\0").ok()?;
                macro_rules! function {
                    ($id:literal, $signature:ty) => {{
                        let address = query($id);
                        if address.is_null() {
                            return None;
                        }
                        std::mem::transmute::<Handle, $signature>(address)
                    }};
                }
                let init = function!(0x0150e828, Init);
                let unload = function!(0xd22bdd7e, Init);
                Some(Self {
                    open: function!(0x0694d52e, Open),
                    destroy: function!(0xdad9cff8, SessionOp),
                    load: function!(0x375dbd6b, SessionOp),
                    save: function!(0xfcbc7e14, SessionOp),
                    global: function!(0x617bff9f, Global),
                    get: function!(0x73bf8338, Get),
                    set: function!(0x577dd202, Set),
                    name: function!(0xd61cbe6e, Name),
                    version: {
                        // Optional: without it, only Driver Default's size stays unknown.
                        let address = query(0x2926aaad);
                        (!address.is_null())
                            .then(|| std::mem::transmute::<Handle, Version>(address))
                    },
                    unload,
                    _library: {
                        if init() != 0 {
                            return None;
                        }
                        lib
                    },
                })
            }
        }
    }

    impl Drop for Driver {
        fn drop(&mut self) {
            // Balance this handle's initialization before releasing the DLL.
            unsafe {
                (self.unload)();
            }
        }
    }

    #[derive(Debug)]
    struct DriverError(i32);

    impl std::fmt::Display for DriverError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "NVIDIA's driver returned status {}.", self.0)
        }
    }

    impl std::error::Error for DriverError {}

    fn checked(status: i32) -> Result<()> {
        if status != 0 {
            return Err(DriverError(status).into());
        }
        Ok(())
    }

    struct Session<'a> {
        api: &'a Driver,
        handle: Handle,
    }
    impl Drop for Session<'_> {
        fn drop(&mut self) {
            // The handle was created by the same live driver.
            unsafe {
                (self.api.destroy)(self.handle);
            }
        }
    }

    impl Session<'_> {
        fn driver_version(&self) -> Option<u32> {
            let mut version = 0;
            let mut branch = [0u8; 64];
            // The branch buffer is an NvAPI_ShortString, as the signature asks.
            let status = unsafe { (self.api.version?)(&mut version, &mut branch) };
            (status == 0).then_some(version)
        }

        fn dword(&self, profile: Handle, id: u32) -> Result<Value> {
            let mut setting = Setting::new();
            // This is a live DRS session and a V1 buffer with its size and version set.
            let status = unsafe { (self.api.get)(self.handle, profile, id, &mut setting) };
            if status == NO_SETTING {
                let mut name = [0u16; 2048];
                let known = unsafe { (self.api.name)(id, name.as_mut_ptr()) } == 0;
                return Ok(if known {
                    Value::Default
                } else {
                    Value::Unknown
                });
            }
            checked(status)?;
            Ok(Value::Set(setting.0[Setting::CURRENT]))
        }
    }

    fn with_profile<T>(
        operation: impl FnOnce(&Session<'_>, Handle) -> Result<T>,
    ) -> Result<Option<T>> {
        let Some(api) = Driver::load() else {
            return Ok(None);
        };
        let mut handle = ptr::null_mut();
        // Session owns the handle until the profile operation completes.
        unsafe {
            checked((api.open)(&mut handle))?;
        }
        let session = Session { api: &api, handle };
        let mut profile = ptr::null_mut();
        unsafe {
            checked((api.load)(handle))?;
            checked((api.global)(handle, &mut profile))?;
        }
        operation(&session, profile).map(Some)
    }

    fn read(session: &Session<'_>, profile: Handle) -> Result<Reading> {
        Ok(Reading {
            version: session.driver_version(),
            enabled: session.dword(profile, CACHE_ENABLED)?,
            size: session.dword(profile, CACHE_SIZE)?,
        })
    }

    /// `None` without NVIDIA's driver.
    fn probe() -> Result<Option<Reading>> {
        with_profile(read)
    }

    enum Write {
        Skipped,
        Saved,
        NeedsAdmin,
    }

    fn adjust() -> Result<Option<(Reading, Write)>> {
        with_profile(|session, profile| {
            let reading = read(session, profile)?;
            if reading.low().is_none() {
                return Ok((reading, Write::Skipped));
            }
            let mut setting = Setting::new();
            setting.0[Setting::ID] = CACHE_SIZE;
            setting.0[Setting::CURRENT] = TARGET_MB;
            // The same live session and profile the reading came from.
            let saved = unsafe {
                checked((session.api.set)(session.handle, profile, &mut setting))
                    .and_then(|()| checked((session.api.save)(session.handle)))
            };
            match saved {
                Err(e)
                    if e.downcast_ref::<DriverError>()
                        .is_some_and(|e| e.0 == NEEDS_ADMIN) =>
                {
                    Ok((reading, Write::NeedsAdmin))
                }
                result => {
                    result.with_context(|| {
                        format!("Could not raise NVIDIA's shader cache ({reading})")
                    })?;
                    Ok((reading, Write::Saved))
                }
            }
        })
    }

    // The helper exits with 0 for a no-op and the saved setting's previous size (1–4095 MB)
    // in the low 12 bits of a tagged code. Bit 12 says the previous size was Driver Default.
    // The normal failure exit code and Windows process exceptions are outside this range.
    const SAVED: u32 = 0x4c53_0000;
    const DEFAULT: u32 = 0x1000;

    pub(super) fn run_helper() -> Result<()> {
        if let Some((before, write)) = adjust()? {
            match write {
                Write::Saved => {
                    let mb = before
                        .low()
                        .context("The driver helper did not read a small cache.")?;
                    let default = if matches!(before.size, Value::Default) {
                        DEFAULT
                    } else {
                        0
                    };
                    std::process::exit((SAVED | default | mb) as i32);
                }
                Write::NeedsAdmin => anyhow::bail!("The driver helper needs administrator rights."),
                Write::Skipped => {}
            }
        }
        Ok(())
    }

    /// The player said no to Windows' administrator prompt for the helper.
    #[derive(Debug)]
    pub struct Declined;

    impl std::fmt::Display for Declined {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Windows' administrator prompt for NVIDIA's shader cache was declined.")
        }
    }

    impl std::error::Error for Declined {}

    /// [`adjust`] when the player asked for it (Settings' button, the build screen's tick): only if the driver
    /// refused it for want of an administrator, through the elevated helper ([`Declined`] when the player says no
    /// to its prompt). Reopen the profile to verify the resulting capacity after the operation.
    pub fn raise() -> (Result<Change>, Result<Option<Reading>>) {
        let change = change_cache();
        (change, probe())
    }

    pub struct Change {
        pub before: String,
        pub saved: bool,
        pub elevated: bool,
    }

    fn change_cache() -> Result<Change> {
        let Some((before, write)) = adjust()? else {
            return Ok(Change {
                before: "driver unavailable".to_owned(),
                saved: false,
                elevated: false,
            });
        };
        let elevated = matches!(write, Write::NeedsAdmin);
        if elevated && let Some(previous) = request_elevation()? {
            return Ok(Change {
                before: previous,
                saved: true,
                elevated,
            });
        }
        Ok(Change {
            before: before.to_string(),
            saved: matches!(write, Write::Saved),
            elevated,
        })
    }

    fn request_elevation() -> Result<Option<String>> {
        use std::os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        };
        use windows_sys::Win32::{
            Foundation::{ERROR_CANCELLED, WAIT_OBJECT_0},
            System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject},
            UI::{
                Shell::{
                    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
                },
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        };
        let exe: Vec<_> = std::env::current_exe()?
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let verb: Vec<_> = "runas\0".encode_utf16().collect();
        let arg: Vec<_> = "--raise-nvidia-shader-cache\0".encode_utf16().collect();
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS,
            lpVerb: verb.as_ptr(),
            lpFile: exe.as_ptr(),
            lpParameters: arg.as_ptr(),
            nShow: SW_SHOWNORMAL,
            ..Default::default()
        };
        // ShellExecuteExW transfers this process handle to us. Wait on the worker thread
        // so the UI stays responsive while UAC or the driver is processing the request.
        let code = unsafe {
            if ShellExecuteExW(&mut info) == 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
                    return Err(Declined.into());
                }
                return Err(error)
                    .context("Windows did not complete the NVIDIA shader cache request.");
            }
            ensure!(
                !info.hProcess.is_null(),
                "Windows did not return the driver helper process."
            );
            let child = OwnedHandle::from_raw_handle(info.hProcess);
            ensure!(
                WaitForSingleObject(child.as_raw_handle(), INFINITE) == WAIT_OBJECT_0,
                "Windows could not wait for the driver helper."
            );
            let mut code = 0;
            ensure!(
                GetExitCodeProcess(child.as_raw_handle(), &mut code) != 0,
                "Windows could not read the driver helper's exit code."
            );
            code
        };
        if code == 0 {
            return Ok(None);
        }
        let mb = code & 0xfff;
        ensure!(
            code & !(DEFAULT | 0xfff) == SAVED && mb != 0,
            "The driver helper could not raise NVIDIA's shader cache (exit code {code})."
        );
        let default = if code & DEFAULT != 0 {
            " on Driver Default"
        } else {
            ""
        };
        Ok(Some(format!("cache on, {mb} MB{default}")))
    }

    pub(crate) fn bind(ui: &crate::MainWindow) {
        let weak = ui.as_weak();
        ui.global::<crate::Game>().on_check_nvidia_cache(move || {
            if let Some(ui) = weak.upgrade() {
                refresh(&ui, false);
            }
        });
        let weak = ui.as_weak();
        ui.global::<crate::Game>().on_raise_nvidia_cache(move || {
            if let Some(ui) = weak.upgrade() {
                refresh(&ui, true);
            }
        });
    }

    fn refresh(ui: &crate::MainWindow, change: bool) {
        let game = ui.global::<crate::Game>();
        if game.get_nvidia_cache_busy()
            || (game.get_busy() && game.get_step() == crate::GameStep::Building)
            || (change
                && (game.get_nvidia_cache_mb() == 0 || game.get_busy() || game.get_playing()))
        {
            return;
        }
        game.set_nvidia_cache_busy(true);
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            let (update, reading) = if change {
                let (update, reading) = raise();
                (update.map(|change| change.saved), reading)
            } else {
                (Ok(false), probe())
            };
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let game = ui.global::<crate::Game>();
                let low = reading
                    .as_ref()
                    .ok()
                    .copied()
                    .flatten()
                    .and_then(|r| r.low());
                game.set_nvidia_cache_mb(low.unwrap_or(0) as i32);
                game.set_nvidia_cache_checking(false);
                game.set_nvidia_cache_busy(false);
                if change {
                    let result = update.and_then(|saved| reading.map(|reading| (saved, reading)));
                    let message = match result {
                        Ok((saved, Some(reading))) => reading.notice(saved),
                        Ok((_, None)) => {
                            "NVIDIA’s driver no longer reports a limited shader cache.".to_owned()
                        }
                        Err(e) => format!("{e:#}"),
                    };
                    ui.set_notice(message.into());
                }
            });
        });
    }

    pub(crate) fn check_for_build(ui: &crate::MainWindow) {
        ui.global::<crate::Game>().set_nvidia_cache_checking(true);
        // A Settings operation already in flight will publish its final reading to the wizard.
        refresh(ui, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn reading(version: Option<u32>, enabled: Value, size: Value) -> Reading {
        Reading {
            version,
            enabled,
            size,
        }
    }

    #[test]
    fn leaves_driver_default_alone_from_r530() {
        for version in [None, Some(53000), Some(56649), Some(62101)] {
            assert_eq!(reading(version, Value::Default, Value::Default).low(), None);
        }
        let old = reading(Some(52999), Value::Default, Value::Default);
        assert_eq!(old.low(), Some(1024));
    }

    #[test]
    fn respects_disabled_unknown_unlimited_and_larger_caches() {
        for (enabled, size) in [
            (Value::Set(0), Value::Set(1024)),
            (Value::Unknown, Value::Set(1024)),
            (Value::Set(1), Value::Unknown),
            (Value::Set(1), Value::Set(0)),
            (Value::Set(1), Value::Set(u32::MAX)),
            (Value::Set(1), Value::Set(4096)),
        ] {
            assert_eq!(reading(None, enabled, size).low(), None);
        }
        // A size set by hand is raised even without a driver version.
        assert_eq!(
            reading(None, Value::Set(1), Value::Set(1024)).low(),
            Some(1024)
        );
    }

    #[test]
    fn does_not_report_driver_default_as_a_size() {
        let default = reading(Some(62101), Value::Default, Value::Default);
        assert!(default.notice(false).contains("Driver Default"));
        assert!(!default.notice(false).contains("4096"));
        assert_eq!(
            default.to_string(),
            "driver 621.01, cache on, size on Driver Default"
        );
    }

    #[test]
    fn confirms_only_a_save_followed_by_an_enabled_target_capacity() {
        let target = reading(None, Value::Default, Value::Set(TARGET_MB));
        assert!(target.confirms_raise(true));
        assert!(!target.confirms_raise(false));
        for (enabled, size) in [
            (Value::Set(0), Value::Set(TARGET_MB)),
            (Value::Set(1), Value::Set(8192)),
            (Value::Set(1), Value::Unknown),
        ] {
            assert!(!reading(None, enabled, size).confirms_raise(true));
        }
    }
}
