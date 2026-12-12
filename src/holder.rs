//! Which other program holds the scanner's camera. Windows keeps that record for its privacy page: a program
//! whose last use has a start and no stop is using a camera now.

/// Programs whose process name says little to the person at the desk (lowercase, no .exe).
const NAMES: [(&str, &str); 6] = [
    ("securescan", "Plustek SecureScan"),
    ("docaction", "Plustek DocAction"),
    ("windowscamera", "Windows Camera"),
    ("obs64", "OBS Studio"),
    ("zoom", "Zoom"),
    ("ms-teams", "Microsoft Teams"),
];

fn friendly(exe: &str) -> String {
    let low = exe.to_lowercase();
    NAMES
        .iter()
        .find(|(p, _)| *p == low)
        .map_or_else(|| exe.to_string(), |(_, n)| n.to_string())
}

/// The program's file name without .exe, from the record's key: its path with '#' for '\'.
fn exe_of(key: &str) -> &str {
    let file = key.rsplit('#').next().unwrap_or(key);
    match file.len().checked_sub(4) {
        Some(i) if file.is_char_boundary(i) && file[i..].eq_ignore_ascii_case(".exe") => &file[..i],
        _ => file,
    }
}

/// The holder among the programs using a camera now. The record does not say which camera: with several
/// on the computer only Plustek's own software is surely on the scanner, unless a scan just failed as busy.
fn pick(using: &[String], running: &[String], surely_scanner: bool) -> Option<String> {
    let alive: Vec<(&String, &str)> = using
        .iter()
        .map(|key| (key, exe_of(key)))
        // A program that crashed leaves its record open for good.
        .filter(|(_, exe)| running.contains(&exe.to_lowercase()))
        .filter(|(_, exe)| !exe.eq_ignore_ascii_case("RoomsClient"))
        .collect();
    alive
        .iter()
        .find(|(key, _)| key.to_lowercase().contains("plustek"))
        .or_else(|| alive.first().filter(|_| surely_scanner))
        .map(|(_, exe)| friendly(exe))
}

/// Who holds the scanner now. `surely_scanner`: the scanner is the only camera here, or it just answered "busy".
pub fn current(surely_scanner: bool) -> Option<String> {
    let using = using_camera();
    if using.is_empty() {
        return None;
    }
    pick(&using, &running_processes(), surely_scanner)
}

/// For a camera that answered "busy": the record first, then any known program that runs.
pub fn after_busy() -> Option<String> {
    current(true).or_else(|| {
        let running = running_processes();
        NAMES
            .iter()
            .find(|(p, _)| running.iter().any(|r| r == p))
            .map(|(_, n)| n.to_string())
    })
}

#[cfg(windows)]
fn using_camera() -> Vec<String> {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    const RECORD: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\webcam\NonPackaged";
    let Ok(root) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(RECORD) else {
        return Vec::new();
    };
    root.enum_keys()
        .flatten()
        .filter(|name| {
            root.open_subkey(name).is_ok_and(|k| {
                k.get_value::<u64, _>("LastUsedTimeStart")
                    .is_ok_and(|t| t != 0)
                    && k.get_value::<u64, _>("LastUsedTimeStop")
                        .is_ok_and(|t| t == 0)
            })
        })
        .collect()
}

#[cfg(not(windows))]
fn using_camera() -> Vec<String> {
    Vec::new()
}

/// Lowercase process names without the .exe suffix.
#[cfg(windows)]
fn running_processes() -> Vec<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    let mut names = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return names;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            let file = String::from_utf16_lossy(&entry.szExeFile[..len]);
            names.push(exe_of(&file).to_lowercase());
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    names.sort();
    names.dedup();
    names
}

#[cfg(not(windows))]
fn running_processes() -> Vec<String> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLUSTEK: &str =
        "C:#Program Files (x86)#Plustek#Plustek SecureScan Series V6.4.4.0#SecureScan.exe";
    const OTHER: &str = "C:#Apps#Кадр.EXE";
    const OURS: &str = "C:#Users#x#RoomsClient.exe";

    fn v(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn plustek_software_is_named_whatever_else_films() {
        let running = v(&["securescan", "кадр"]);
        assert_eq!(
            pick(&v(&[OTHER, PLUSTEK]), &running, false).as_deref(),
            Some("Plustek SecureScan")
        );
    }

    #[test]
    fn another_program_counts_only_when_it_must_be_the_scanner() {
        let running = v(&["кадр"]);
        assert_eq!(pick(&v(&[OTHER]), &running, false), None);
        assert_eq!(pick(&v(&[OTHER]), &running, true).as_deref(), Some("Кадр"));
    }

    #[test]
    fn a_crashed_program_and_our_own_do_not_count() {
        assert_eq!(pick(&v(&[PLUSTEK]), &v(&["explorer"]), true), None);
        assert_eq!(pick(&v(&[OURS]), &v(&["roomsclient"]), true), None);
    }
}
