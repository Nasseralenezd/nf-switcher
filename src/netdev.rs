// Turning a network adapter on and off, as the Enable and Disable buttons in Settings › Network adapters do: the
// adapter's device is disabled (it stays disabled after a restart, until it's enabled again) or enabled. Needs admin.
//
// A disabled adapter has no interface in the IP stack, so IP Helper (net.rs) doesn't list it at all; disabled() finds
// them with CfgMgr32 instead, which is cheap enough for every adapter change. Switching goes through SetupAPI's
// DIF_PROPERTYCHANGE, as Device Manager and devcon do, so the network class installer takes part. It can take a few
// seconds (the driver stops or starts), so the flyout runs it on its own thread.
use crate::net::Kind;
use std::sync::Mutex;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::System::Registry::{RegCloseKey, RegGetValueW, HKEY, KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};

/// The network adapters' device setup class, as CM_GETIDLIST_FILTER_CLASS wants it.
const NET_CLASS: &str = "{4d36e972-e325-11ce-bfc1-08002be10318}";
/// Characteristics: a physical adapter (not Hyper-V, a VPN or Wi-Fi Direct).
const NCF_PHYSICAL: u32 = 0x4;
/// *PhysicalMediaType: NdisPhysicalMedium802_3, a wired adapter.
const MEDIUM_802_3: u32 = 14;

/// A physical Wi-Fi or Ethernet adapter whose device is disabled.
#[derive(Clone, Debug, PartialEq)]
pub struct Disabled {
    /// NetCfgInstanceId, "{GUID}": IP Helper's AdapterName once it's enabled again.
    pub guid: String,
    pub kind: Kind,
    /// Its interface LUID, which NDIS keeps for the adapter: the same once it's enabled again.
    pub luid: u64,
    /// The connection's name: "Ethernet", "Wi-Fi".
    pub alias: String,
    pub desc: String,
    pub wired: bool,
}

/// An interface LUID as NDIS makes it (NET_LUID_LH: 24 reserved bits, NetLuidIndex, IfType).
pub fn luid(if_type: u32, net_luid_index: u32) -> u64 {
    ((if_type as u64 & 0xFFFF) << 48) | ((net_luid_index as u64 & 0xFF_FFFF) << 24)
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

impl Key {
    fn dword(&self, name: PCWSTR) -> Option<u32> {
        let mut v = 0u32;
        let mut size = 4u32;
        let r = unsafe { RegGetValueW(self.0, PCWSTR::null(), name, RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as *mut _), Some(&mut size)) };
        r.is_ok().then_some(v)
    }

    fn string(&self, name: PCWSTR) -> Option<String> {
        let mut buf = vec![0u16; 512];
        let mut size = (buf.len() * 2) as u32;
        let r = unsafe { RegGetValueW(self.0, PCWSTR::null(), name, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut size)) };
        r.is_ok().then(|| wide_str(&buf[..(size as usize / 2).min(buf.len())]))
    }
}

fn wide_str(s: &[u16]) -> String {
    String::from_utf16_lossy(&s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())])
}

/// Every network adapter device that's present (disabled ones included): (device instance ID, devnode).
fn net_devices() -> Vec<(String, u32)> {
    let flags = CM_GETIDLIST_FILTER_CLASS | CM_GETIDLIST_FILTER_PRESENT;
    let class = HSTRING::from(NET_CLASS);
    let mut buf: Vec<u16>;
    loop {
        let mut len = 0u32;
        if unsafe { CM_Get_Device_ID_List_SizeW(&mut len, &class, flags) } != CR_SUCCESS || len == 0 {
            return Vec::new();
        }
        buf = vec![0u16; len as usize];
        match unsafe { CM_Get_Device_ID_ListW(&class, &mut buf, flags) } {
            CR_SUCCESS => break,
            // A device came in between the two calls.
            CR_BUFFER_SMALL => continue,
            _ => return Vec::new(),
        }
    }
    buf.split(|&c| c == 0)
        .filter(|id| !id.is_empty())
        .filter_map(|id| {
            let id = String::from_utf16_lossy(id);
            let mut dev = 0u32;
            let r = unsafe { CM_Locate_DevNodeW(&mut dev, &HSTRING::from(id.as_str()), CM_LOCATE_DEVNODE_NORMAL) };
            (r == CR_SUCCESS).then_some((id, dev))
        })
        .collect()
}

/// The device's driver key (Control\Class\{net class}\00xx), where NDIS keeps the adapter's settings.
fn driver_key(dev: u32) -> Option<Key> {
    let mut k = HKEY::default();
    let r = unsafe { CM_Open_DevNode_Key(dev, KEY_READ.0, 0, RegDisposition_OpenExisting, &mut k, CM_REGISTRY_SOFTWARE) };
    (r == CR_SUCCESS).then_some(Key(k))
}

/// Disabled by someone (here, Settings, Device Manager): "This device is disabled. (Code 22)".
fn is_disabled(dev: u32) -> bool {
    let (mut status, mut problem) = (CM_DEVNODE_STATUS_FLAGS(0), CM_PROB(0));
    let r = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, dev, 0) };
    r == CR_SUCCESS && status.0 & DN_HAS_PROBLEM.0 != 0 && problem == CM_PROB_DISABLED
}

fn device_text(dev: u32, property: u32) -> Option<String> {
    let mut buf = vec![0u16; 256];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe { CM_Get_DevNode_Registry_PropertyW(dev, property, None, Some(buf.as_mut_ptr() as *mut _), &mut size, 0) };
    (r == CR_SUCCESS).then(|| wide_str(&buf[..(size as usize / 2).min(buf.len())])).filter(|s| !s.is_empty())
}

/// Created by Windows rather than found on a bus (PCI, USB, Bluetooth): WAN miniports, the kernel debugger's adapter.
fn software(instance_id: &str) -> bool {
    let bus = instance_id.split('\\').next().unwrap_or("");
    bus.eq_ignore_ascii_case("ROOT") || bus.eq_ignore_ascii_case("SWD")
}

/// The physical Wi-Fi and Ethernet adapters that are disabled.
pub fn disabled() -> Vec<Disabled> {
    let mut out = Vec::new();
    for (id, dev) in net_devices() {
        if software(&id) || !is_disabled(dev) {
            continue;
        }
        let Some(k) = driver_key(dev) else { continue };
        let kind = match k.dword(w!("*IfType")) {
            Some(crate::net::IF_TYPE_WIFI) => Kind::Wifi,
            Some(crate::net::IF_TYPE_ETHERNET) => Kind::Ethernet,
            _ => continue,
        };
        if k.dword(w!("Characteristics")).unwrap_or(0) & NCF_PHYSICAL == 0 {
            continue;
        }
        let (Some(guid), Some(index)) = (k.string(w!("NetCfgInstanceId")), k.dword(w!("NetLuidIndex"))) else { continue };
        let if_type = if kind == Kind::Wifi { crate::net::IF_TYPE_WIFI } else { crate::net::IF_TYPE_ETHERNET };
        let conn = format!(r"SYSTEM\CurrentControlSet\Control\Network\{NET_CLASS}\{guid}\Connection");
        let alias = crate::installer::reg_read(&conn, "Name")
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| if kind == Kind::Wifi { "Wi-Fi" } else { "Ethernet" }.into());
        let desc = device_text(dev, CM_DRP_FRIENDLYNAME)
            .or_else(|| k.string(w!("DriverDesc")))
            .or_else(|| device_text(dev, CM_DRP_DEVICEDESC))
            .unwrap_or_default();
        let wired = k.dword(w!("*PhysicalMediaType")) == Some(MEDIUM_802_3);
        out.push(Disabled { guid, kind, luid: luid(if_type, index), alias, desc, wired });
    }
    out
}

/// The device instance ID of the adapter with this NetCfgInstanceId.
fn instance_of(guid: &str) -> Option<String> {
    net_devices().into_iter().find_map(|(id, dev)| {
        let g = driver_key(dev)?.string(w!("NetCfgInstanceId"))?;
        g.eq_ignore_ascii_case(guid).then_some(id)
    })
}

struct DevList(HDEVINFO);

impl Drop for DevList {
    fn drop(&mut self) {
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

/// Enables or disables the adapter's device (needs admin), as devcon does: a disable for the current hardware profile,
/// the way Network Connections does it, and an enable that clears both kinds, so an adapter disabled anywhere (here,
/// Settings, Device Manager) comes back. Returns whether Windows needs a restart to finish.
pub fn set_enabled(guid: &str, enable: bool) -> Result<bool, String> {
    let id = instance_of(guid).ok_or("the adapter isn't there any more")?;
    unsafe {
        let list = DevList(SetupDiCreateDeviceInfoList(Some(&GUID_DEVCLASS_NET), None).map_err(|e| e.message())?);
        let mut d = SP_DEVINFO_DATA { cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        SetupDiOpenDeviceInfoW(list.0, &HSTRING::from(id.as_str()), None, 0, Some(&mut d)).map_err(|e| e.message())?;
        let change = |scope: SETUP_DI_PROPERTY_CHANGE_SCOPE| -> windows::core::Result<()> {
            let p = SP_PROPCHANGE_PARAMS {
                ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                    cbSize: std::mem::size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                    InstallFunction: DIF_PROPERTYCHANGE,
                },
                StateChange: if enable { DICS_ENABLE } else { DICS_DISABLE },
                Scope: scope,
                HwProfile: 0,
            };
            // The header leads the whole SP_PROPCHANGE_PARAMS, which is what SetupAPI reads.
            let header = &p as *const SP_PROPCHANGE_PARAMS as *const SP_CLASSINSTALL_HEADER;
            SetupDiSetClassInstallParamsW(list.0, Some(&d), Some(header), std::mem::size_of_val(&p) as u32)?;
            SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, list.0, Some(&d))
        };
        if enable {
            // May fail when it was only disabled for this profile; the profile's enable below then says so.
            let _ = change(DICS_FLAG_GLOBAL);
        }
        change(DICS_FLAG_CONFIGSPECIFIC).map_err(|e| e.message())?;
        let mut params: SP_DEVINSTALL_PARAMS_W = std::mem::zeroed();
        params.cbSize = std::mem::size_of::<SP_DEVINSTALL_PARAMS_W>() as u32;
        let restart = SetupDiGetDeviceInstallParamsW(list.0, Some(&d), &mut params).is_ok()
            && params.Flags.0 & (DI_NEEDREBOOT.0 | DI_NEEDRESTART.0) != 0;
        Ok(restart)
    }
}

/// What a switch on its own thread came to.
#[derive(Clone, Debug, PartialEq)]
pub struct Switched {
    pub guid: String,
    pub enable: bool,
    /// Ok(true): done, but Windows finishes it at the next restart.
    pub result: Result<bool, String>,
}

static SWITCHED: Mutex<Option<Switched>> = Mutex::new(None);

/// set_enabled() on its own thread; `done` runs when it's finished and take_switched() has the result.
pub fn set_enabled_async(guid: String, enable: bool, done: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || {
        let result = set_enabled(&guid, enable);
        if let Ok(mut slot) = SWITCHED.lock() {
            *slot = Some(Switched { guid, enable, result });
        }
        done();
    });
}

pub fn take_switched() -> Option<Switched> {
    SWITCHED.lock().ok().and_then(|mut s| s.take())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luids_are_made_as_ndis_makes_them() {
        // As Get-NetAdapter shows them (NetLuid): an Ethernet adapter with NetLuidIndex 0x8001, a Wi-Fi one with 0x8000.
        assert_eq!(luid(6, 0x8001), 1_689_399_632_855_040);
        assert_eq!(luid(71, 0x8000), 19_985_273_102_270_464);
    }

    #[test]
    fn only_adapters_on_a_bus_count() {
        assert!(software(r"ROOT\KDNIC\0000") && software(r"SWD\MSRRAS\MS_NDISWANIP") && software(r"root\net\0001"));
        assert!(!software(r"PCI\VEN_10EC&DEV_8125&SUBSYS_86771043&REV_05\01000000684CE00000") && !software(r"USB\VID_0BDA&PID_8153\0001"));
    }

    #[test]
    fn disabled_adapters_are_read_without_changing_them() {
        // Read-only: on most PCs nothing is disabled, so the list is empty.
        for d in disabled() {
            assert!(d.guid.starts_with('{') && d.luid != 0, "{d:?}");
        }
        assert!(net_devices().iter().all(|(id, _)| !id.is_empty()));
    }
}
