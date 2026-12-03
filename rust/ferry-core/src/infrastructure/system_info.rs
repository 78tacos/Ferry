//! What this PC is: Windows version, hardware, domain or Entra ID join, drives.

use windows::Win32::NetworkManagement::NetManagement::{
    NETSETUP_JOIN_STATUS, NetApiBufferFree, NetGetJoinInformation, NetSetupDomainName,
};
use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};
use windows::Win32::System::SystemInformation::{
    GetNativeSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

use crate::infrastructure::registry::RegKey;
use crate::infrastructure::{log, paths, system_time};
use crate::model::{DriveSummary, MachineInfo};

const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;

pub fn app_version() -> &'static str {
    crate::APP_VERSION
}

pub fn collect() -> MachineInfo {
    let mut info = MachineInfo {
        computer_name: system_time::computer_name(),
        architecture: architecture(),
        app_version: app_version().into(),
        memory_bytes: total_memory() as i64,
        ..MachineInfo::default()
    };

    if let Ok(cv) = RegKey::hklm().open(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion") {
        let mut product = cv.get_text("ProductName").unwrap_or_else(|| "Windows".into());
        let build: u32 = cv.get_string("CurrentBuild").and_then(|b| b.trim().parse().ok()).unwrap_or(0);
        // ProductName still says "Windows 10" on Windows 11.
        if build >= 22000 {
            product = product.replace("Windows 10", "Windows 11");
        }
        info.os_name = product;
        info.os_display_version =
            cv.get_text("DisplayVersion").or_else(|| cv.get_text("ReleaseId")).unwrap_or_default();
        let ubr = cv.get_dword("UBR").unwrap_or(0);
        info.os_version = format!("10.0.{build}.{ubr}");
    } else {
        info.os_name = "Windows".into();
    }

    if let Ok(bios) = RegKey::hklm().open(r"HARDWARE\DESCRIPTION\System\BIOS") {
        info.manufacturer = bios.get_string("SystemManufacturer").unwrap_or_default().trim().to_string();
        info.model = bios.get_string("SystemProductName").unwrap_or_default().trim().to_string();
    }

    let (domain, ad_joined) = domain_join();
    let (entra, tenant) = entra_join();
    info.domain_name = if ad_joined {
        domain
    } else if entra {
        tenant
    } else {
        None
    };
    info.join_type = match (ad_joined, entra) {
        (true, true) => "Hybrid (Active Directory + Microsoft Entra ID)",
        (true, false) => "Active Directory",
        (false, true) => "Microsoft Entra ID",
        _ => "Workgroup",
    }
    .into();

    info.drives = drives();
    info.refresh();
    info
}

/// Fixed and removable drives that are ready.
pub fn drives() -> Vec<DriveSummary> {
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let name = format!("{}:\\", (b'A' + i as u8) as char);
        let root = HSTRING::from(name.as_str());
        let kind = unsafe { GetDriveTypeW(&root) };
        if kind != DRIVE_FIXED && kind != DRIVE_REMOVABLE {
            continue;
        }
        let mut label = [0u16; 261];
        let mut format = [0u16; 64];
        // Card readers and the like report not ready.
        if unsafe { GetVolumeInformationW(&root, Some(&mut label), None, None, None, Some(&mut format)) }.is_err() {
            continue;
        }
        let (mut free, mut total) = (0u64, 0u64);
        let _ = unsafe { GetDiskFreeSpaceExW(&root, Some(&mut free), Some(&mut total), None) };
        drives.push(DriveSummary {
            name,
            label: wide_text(&label),
            format: wide_text(&format),
            total_bytes: total as i64,
            free_bytes: free as i64,
            is_removable: kind == DRIVE_REMOVABLE,
        });
    }
    drives
}

/// Free space on the drive that holds `path`, or 0 if it can't be read.
pub fn free_space(path: &str) -> i64 {
    let full = std::path::absolute(path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| path.to_string());
    let Some(mut root) = paths::path_root(&full) else { return 0 };
    if !root.ends_with('\\') {
        root.push('\\');
    }
    let mut free = 0u64;
    match unsafe { GetDiskFreeSpaceExW(&HSTRING::from(root.as_str()), Some(&mut free), None, None) } {
        Ok(()) => free as i64,
        Err(_) => 0,
    }
}

fn wide_text(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn architecture() -> String {
    let mut si = SYSTEM_INFO::default();
    unsafe { GetNativeSystemInfo(&mut si) };
    match unsafe { si.Anonymous.Anonymous.wProcessorArchitecture.0 } {
        9 => "X64",
        12 => "Arm64",
        5 => "Arm",
        0 => "X86",
        _ => "Unknown",
    }
    .into()
}

fn total_memory() -> u64 {
    let mut status = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok() { status.ullTotalPhys } else { 0 }
}

fn domain_join() -> (Option<String>, bool) {
    let mut buffer = PWSTR::null();
    let mut status = NETSETUP_JOIN_STATUS(0);
    let code = unsafe { NetGetJoinInformation(PCWSTR::null(), &mut buffer, &mut status) };
    if code != 0 {
        log::debug(format!("NetGetJoinInformation failed: {code}"));
        return (None, false);
    }
    let name = unsafe { buffer.to_string() }.ok();
    unsafe { NetApiBufferFree(Some(buffer.0 as *const _)) };
    (name, status == NetSetupDomainName)
}

fn entra_join() -> (bool, Option<String>) {
    let hklm = RegKey::hklm();
    let joined = hklm
        .open(r"SYSTEM\CurrentControlSet\Control\CloudDomainJoin\JoinInfo")
        .ok()
        .and_then(|k| k.subkey_names().ok())
        .is_some_and(|n| !n.is_empty());
    if !joined {
        return (false, None);
    }
    let tenant = hklm.open(r"SYSTEM\CurrentControlSet\Control\CloudDomainJoin\TenantInfo").ok().and_then(|info| {
        let id = info.subkey_names().ok()?.into_iter().next()?;
        Some(info.open(&id).ok().and_then(|t| t.get_text("DisplayName")).unwrap_or(id))
    });
    (true, tenant)
}
