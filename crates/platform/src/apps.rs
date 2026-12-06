use std::sync::Mutex;
use std::time::{Duration, Instant};
use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, SHGetKnownFolderItem,
    KF_FLAG_DEFAULT, SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    pub name: String,
    pub path: String,
    pub listed: bool,
}

static CACHE: Mutex<Option<(Instant, Vec<App>)>> = Mutex::new(None);
static LOADING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn load() -> Vec<App> {
    let mut out = Vec::new();
    unsafe {
        let Ok(folder) =
            SHGetKnownFolderItem::<IShellItem>(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)
        else {
            return out;
        };
        let Ok(en) = folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else {
            return out;
        };
        loop {
            let mut batch: [Option<IShellItem>; 16] = Default::default();
            let mut got = 0u32;
            if en.Next(&mut batch, Some(&mut got)).is_err() || got == 0 {
                break;
            }
            for item in batch.iter().take(got as usize).flatten() {
                let name = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok().and_then(|p| {
                    let s = p.to_string().ok();
                    CoTaskMemFree(Some(p.0 as *const _));
                    s
                });
                let rel = item
                    .GetDisplayName(SIGDN_PARENTRELATIVEPARSING)
                    .ok()
                    .and_then(|p| {
                        let s = p.to_string().ok();
                        CoTaskMemFree(Some(p.0 as *const _));
                        s
                    });
                if let (Some(name), Some(rel)) = (name, rel) {
                    if !name.trim().is_empty() {
                        out.push(App {
                            name,
                            path: format!("shell:AppsFolder\\{rel}"),
                            listed: true,
                        });
                    }
                }
            }
        }
    }
    for app in crate::tray::tray_apps(std::process::id()) {
        out.push(App {
            name: app.name,
            path: app.path,
            listed: true,
        });
    }
    deduplicate(&mut out);
    out
}

fn name_key(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn deduplicate(apps: &mut Vec<App>) {
    let mut paths = HashSet::new();
    let mut names = HashSet::new();
    apps.retain(|app| {
        !app.path.is_empty()
            && paths.insert(azr_core::dock::items::key_of(&app.path))
            && names.insert(name_key(&app.name))
    });
    apps.sort_by_cached_key(|app| name_key(&app.name));
}

pub fn executable(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

fn file_app(path: PathBuf) -> App {
    let path = path.to_string_lossy().into_owned();
    App {
        name: azr_core::dock::items::name_from_path(&path),
        path,
        listed: false,
    }
}

pub fn exact_executable(query: &str) -> Option<App> {
    let query = query.trim().trim_matches('"');
    if query.starts_with("\\\\") {
        return None;
    }
    let path = PathBuf::from(query);
    (path.is_absolute() && executable(&path) && path.is_file()).then(|| file_app(path))
}

fn discover_executables() -> Vec<App> {
    let mut queue = VecDeque::new();
    if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
        for name in ["Desktop", "Downloads", "Documents", "Apps", "PortableApps"] {
            queue.push_back((home.join(name), 0));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        queue.push_back((local.join("Programs"), 0));
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(path) = std::env::var_os(var) {
            queue.push_back((PathBuf::from(path), 0));
        }
    }
    let mut out = Vec::new();
    let start = Instant::now();
    let mut visited = 0;
    while let Some((dir, depth)) = queue.pop_front() {
        if start.elapsed() >= Duration::from_secs(3) || visited >= 25_000 {
            break;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited >= 25_000 || start.elapsed() >= Duration::from_secs(3) {
                break;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if kind.is_dir()
                && depth < 4
                && !name.starts_with('.')
                && !matches!(
                    name.as_str(),
                    "node_modules" | "windowsapps" | "microsoft" | "target" | "packages"
                )
            {
                queue.push_back((path, depth + 1));
            } else if kind.is_file()
                && executable(&path)
                && !["unins", "setup", "update", "crash", "installer"]
                    .iter()
                    .any(|part| name.contains(part))
            {
                out.push(file_app(path));
            }
        }
    }
    out
}

fn publish(list: Vec<App>) -> bool {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let changed = cache.as_ref().is_none_or(|(_, old)| *old != list);
    *cache = Some((Instant::now(), list));
    changed
}

pub fn refresh(notify: impl Fn() + Send + 'static) {
    if CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|(at, apps)| !apps.is_empty() && at.elapsed() < Duration::from_secs(60))
    {
        return;
    }
    if LOADING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(move || {
        let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        let mut list = if initialized { load() } else { Vec::new() };
        if initialized {
            unsafe { windows::Win32::System::Com::CoUninitialize() }
        }
        if !is_loaded() && publish(list.clone()) {
            notify();
        }
        list.extend(discover_executables());
        deduplicate(&mut list);
        let changed = publish(list);
        LOADING.store(false, std::sync::atomic::Ordering::Release);
        if changed {
            notify();
        }
    });
}

pub fn snapshot() -> Vec<App> {
    CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|(_, apps)| apps.clone())
        .unwrap_or_default()
}

pub fn is_loaded() -> bool {
    CACHE.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_app_takes_precedence_over_executable_alias() {
        let mut apps = vec![
            App {
                name: "EVKey".into(),
                path: "shell:AppsFolder\\EVKey".into(),
                listed: true,
            },
            App {
                name: " evkey ".into(),
                path: "C:\\Tools\\EVKey.exe".into(),
                listed: false,
            },
        ];
        deduplicate(&mut apps);
        assert_eq!(apps.len(), 1);
        assert!(apps[0].listed);
        assert!(executable(Path::new("C:\\Tools\\EVKey64.EXE")));
        assert!(exact_executable("EVKey64.exe").is_none());
    }
}
