use serde_json::{json, Value};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct IosDevice {
    pub name: String,
    pub udid: String,
    pub state: String,
    pub runtime: String,
    pub is_real: bool,
}

pub fn list_simulators() -> Result<Vec<IosDevice>, String> {
    let output = Command::new("xcrun")
        .args(["simctl", "list", "devices", "--json"])
        .output()
        .map_err(|e| format!("Failed to run xcrun simctl: {}", e))?;

    if !output.status.success() {
        return Err("xcrun simctl failed. Xcode may not be installed.".to_string());
    }

    let json_str = String::from_utf8_lossy(&output.stdout);
    let parsed: Value =
        serde_json::from_str(&json_str).map_err(|e| format!("Failed to parse simctl: {}", e))?;

    let mut devices = Vec::new();
    if let Some(device_map) = parsed.get("devices").and_then(|v| v.as_object()) {
        for (runtime, device_list) in device_map {
            if let Some(arr) = device_list.as_array() {
                for device in arr {
                    let name = device
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let udid = device
                        .get("udid")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let state = device
                        .get("state")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    devices.push(IosDevice {
                        name,
                        udid,
                        state,
                        runtime: runtime.clone(),
                        is_real: false,
                    });
                }
            }
        }
    }
    Ok(devices)
}

pub fn list_real_devices() -> Result<Vec<IosDevice>, String> {
    let output = Command::new("xcrun")
        .args(["xctrace", "list", "devices"])
        .output()
        .map_err(|e| format!("Failed to run xcrun xctrace: {}", e))?;

    if !output.status.success() {
        return Ok(Vec::new());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut devices = Vec::new();
    let mut in_devices = false;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("== Devices ==") {
            in_devices = true;
            continue;
        }
        if trimmed.starts_with("== Simulators ==") {
            break;
        }
        if !in_devices || trimmed.is_empty() {
            continue;
        }
        if let Some(device) = parse_xctrace_device_line(trimmed) {
            devices.push(device);
        }
    }

    Ok(devices)
}

/// One line of `xctrace list devices`, formatted
/// `Device Name (OS Version) (UDID)`. The OS version kept in `runtime` is what
/// the device list prints, so dropping it leaves a bare `()` in the output.
fn parse_xctrace_device_line(line: &str) -> Option<IosDevice> {
    if !line.ends_with(')') {
        return None;
    }
    let udid_start = line.rfind('(')?;
    let udid = &line[udid_start + 1..line.len() - 1];
    // Validate it looks like a UDID (contains hyphens)
    if !(udid.contains('-') && udid.len() > 20) {
        return None;
    }
    let name_part = line[..udid_start].trim();
    let (name, runtime) = match name_part.strip_suffix(')').and_then(|rest| {
        rest.rfind('(')
            .map(|paren_pos| (rest[..paren_pos].trim(), &rest[paren_pos + 1..]))
    }) {
        Some((name, version)) => (name.to_string(), runtime_label(version)),
        None => (name_part.to_string(), String::new()),
    };
    Some(IosDevice {
        name,
        udid: udid.to_string(),
        state: "Connected".to_string(),
        runtime,
        is_real: true,
    })
}

/// `xctrace` prints the OS version alone (`18.0`), so label it the way the iOS
/// docs show it (`iOS 18.0`). Anything else is kept as printed.
fn runtime_label(version: &str) -> String {
    let version = version.trim();
    if version.is_empty() {
        return String::new();
    }
    let numeric = version
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    if numeric {
        format!("iOS {}", version)
    } else {
        version.to_string()
    }
}

pub fn list_all_devices() -> Result<Vec<IosDevice>, String> {
    let mut all = list_simulators().unwrap_or_default();
    all.extend(list_real_devices().unwrap_or_default());
    Ok(all)
}

pub fn boot_simulator(udid: &str) -> Result<(), String> {
    let output = Command::new("xcrun")
        .args(["simctl", "boot", udid])
        .output()
        .map_err(|e| format!("Failed to boot simulator: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("current state: Booted") {
            return Ok(());
        }
        return Err(format!("Failed to boot simulator {}: {}", udid, stderr));
    }
    Ok(())
}

pub fn select_device(device_name: Option<&str>, udid: Option<&str>) -> Result<IosDevice, String> {
    if let Some(u) = udid {
        let devices = list_all_devices()?;
        return devices
            .into_iter()
            .find(|d| d.udid == u)
            .ok_or_else(|| format!("Device with UDID '{}' not found", u));
    }

    if let Some(name) = device_name {
        let devices = list_all_devices()?;
        return devices
            .into_iter()
            .find(|d| d.name.to_lowercase().contains(&name.to_lowercase()))
            .ok_or_else(|| format!("Device '{}' not found", name));
    }

    // Default: prefer most recent iPhone, prefer Pro
    let devices = list_simulators()?;
    let iphone_devices: Vec<&IosDevice> = devices
        .iter()
        .filter(|d| d.name.starts_with("iPhone"))
        .collect();

    if iphone_devices.is_empty() {
        return devices
            .into_iter()
            .next()
            .ok_or("No iOS simulators found".to_string());
    }

    // Prefer Pro models
    if let Some(pro) = iphone_devices.iter().find(|d| d.name.contains("Pro")) {
        return Ok((*pro).clone());
    }

    Ok((*iphone_devices.last().unwrap()).clone())
}

pub fn to_device_json(devices: &[IosDevice]) -> Value {
    let list: Vec<Value> = devices
        .iter()
        .map(|d| {
            json!({
                "name": d.name,
                "udid": d.udid,
                "state": d.state,
                "runtime": d.runtime,
                "isReal": d.is_real,
            })
        })
        .collect();
    json!({ "devices": list })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ios_device_struct() {
        let device = IosDevice {
            name: "iPhone 15 Pro".to_string(),
            udid: "ABC-123".to_string(),
            state: "Booted".to_string(),
            runtime: "iOS-17-0".to_string(),
            is_real: false,
        };
        assert_eq!(device.name, "iPhone 15 Pro");
        assert!(!device.is_real);
    }

    #[test]
    fn test_to_device_json() {
        let devices = vec![IosDevice {
            name: "Test".to_string(),
            udid: "123".to_string(),
            state: "Shutdown".to_string(),
            runtime: "iOS-17".to_string(),
            is_real: false,
        }];
        let json = to_device_json(&devices);
        assert!(json.get("devices").unwrap().as_array().unwrap().len() == 1);
    }

    #[test]
    fn test_parse_xctrace_line_keeps_the_os_version() {
        let device =
            parse_xctrace_device_line("John's iPhone (18.0) (00008120-001A2C3E0E91801E)").unwrap();
        assert_eq!(device.name, "John's iPhone");
        assert_eq!(device.udid, "00008120-001A2C3E0E91801E");
        assert_eq!(device.runtime, "iOS 18.0");
        assert!(device.is_real);
        // The device list prints this runtime, so it must not be empty.
        assert!(!device.runtime.is_empty());
    }

    #[test]
    fn test_parse_xctrace_line_keeps_a_parenthesized_device_name() {
        let device =
            parse_xctrace_device_line("iPad Pro 13-inch (M4) (17.4) (00008110-000A1B2C3D4E5F6)")
                .unwrap();
        assert_eq!(device.name, "iPad Pro 13-inch (M4)");
        assert_eq!(device.runtime, "iOS 17.4");
    }

    #[test]
    fn test_parse_xctrace_line_without_a_version() {
        let device =
            parse_xctrace_device_line("John's iPhone (00008120-001A2C3E0E91801E)").unwrap();
        assert_eq!(device.name, "John's iPhone");
        assert_eq!(device.runtime, "");
    }

    #[test]
    fn test_parse_xctrace_line_ignores_section_headings_and_noise() {
        assert!(parse_xctrace_device_line("== Devices ==").is_none());
        assert!(parse_xctrace_device_line("").is_none());
        assert!(parse_xctrace_device_line("John's iPhone (18.0)").is_none());
    }

    #[test]
    fn test_runtime_label_matches_the_documented_form() {
        assert_eq!(runtime_label("18.0"), "iOS 18.0");
        assert_eq!(runtime_label(" 17.4 "), "iOS 17.4");
        assert_eq!(runtime_label(""), "");
        // A non-numeric version is printed as it comes.
        assert_eq!(runtime_label("iOS 18.0"), "iOS 18.0");
    }
}
