use std::path::PathBuf;
use std::time::SystemTime;

pub struct Destination {
    pub name: String,
    pub path: String,
    pub icon: Option<crate::icons::Bitmap>,
}

pub fn app_id(path: &str) -> Option<&str> {
    let (prefix, launch_id) = path.split_once('\\')?;
    (prefix.eq_ignore_ascii_case("shell:AppsFolder") && !launch_id.is_empty()).then_some(launch_id)
}

pub fn office_id(path: &str) -> Option<&'static str> {
    match path
        .rsplit(['/', '\\'])
        .next()?
        .to_ascii_lowercase()
        .as_str()
    {
        "winword.exe" => Some("Microsoft.Office.WINWORD.EXE.15"),
        "excel.exe" => Some("Microsoft.Office.EXCEL.EXE.15"),
        "powerpnt.exe" => Some("Microsoft.Office.POWERPNT.EXE.15"),
        _ => None,
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn word_history_uses_its_own_identity() {
        assert_eq!(
            app_id("shell:AppsFolder\\Contoso.Office!Word"),
            Some("Contoso.Office!Word")
        );
        assert_eq!(
            office_id("C:\\Office\\WINWORD.EXE"),
            Some("Microsoft.Office.WINWORD.EXE.15")
        );
        assert_eq!(
            office_id("C:\\Office\\POWERPNT.EXE"),
            Some("Microsoft.Office.POWERPNT.EXE.15")
        );
        assert_eq!(app_id("C:\\Office\\WINWORD.EXE"), None);
        assert_eq!(office_id("C:\\Tools\\app.exe"), None);
    }
}

fn destination_icon(path: &str, size: i32) -> Option<crate::icons::Bitmap> {
    use windows::core::{HSTRING, PCWSTR, PWSTR};
    use windows::Win32::UI::Shell::{AssocQueryStringW, ASSOCF_NONE, ASSOCSTR_EXECUTABLE};

    if !path.starts_with(r"\\") {
        if let Some(icon) = crate::icons::load(path, size) {
            return Some(icon);
        }
    }
    let ext = std::path::Path::new(path).extension()?.to_str()?;
    let mut executable = [0u16; 1024];
    let mut len = executable.len() as u32;
    let result = unsafe {
        AssocQueryStringW(
            ASSOCF_NONE,
            ASSOCSTR_EXECUTABLE,
            &HSTRING::from(format!(".{ext}")),
            PCWSTR::null(),
            Some(PWSTR(executable.as_mut_ptr())),
            &mut len,
        )
    };
    if result.is_err() || len < 2 || len as usize > executable.len() {
        return None;
    }
    let executable = String::from_utf16_lossy(&executable[..len as usize - 1]);
    if !std::path::Path::new(&executable).is_absolute() || executable.starts_with(r"\\") {
        return None;
    }
    crate::icons::load(&executable, size)
}

pub fn for_app(ids: &[String], max: u32, icon_size: i32) -> Vec<Destination> {
    use windows::core::{IUnknown, Interface, HSTRING};
    use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{
        ApplicationDocumentLists, Common::IObjectArray, IApplicationDocumentLists, IShellItem,
        IShellLinkW, ADLT_RECENT, SIGDN_FILESYSPATH,
    };
    let mut out: Vec<Destination> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        let array = unsafe {
            CoCreateInstance::<_, IApplicationDocumentLists>(
                &ApplicationDocumentLists,
                None,
                CLSCTX_INPROC_SERVER,
            )
            .and_then(|list| {
                list.SetAppID(&HSTRING::from(id))?;
                list.GetList::<IObjectArray>(ADLT_RECENT, max)
            })
        };
        let Ok(items) = array else { continue };
        for i in 0..unsafe { items.GetCount().unwrap_or(0) }.min(max) {
            let Ok(item) = (unsafe { items.GetAt::<IUnknown>(i) }) else {
                continue;
            };
            let path = unsafe {
                if let Ok(shell) = item.cast::<IShellItem>() {
                    shell.GetDisplayName(SIGDN_FILESYSPATH).ok().and_then(|p| {
                        let path = p.to_string().ok();
                        CoTaskMemFree(Some(p.0.cast()));
                        path
                    })
                } else if let Ok(link) = item.cast::<IShellLinkW>() {
                    let mut args = [0; 2];
                    let mut path = [0; 32768];
                    if link.GetArguments(&mut args).is_ok()
                        && args[0] == 0
                        && link.GetPath(&mut path, std::ptr::null_mut(), 0).is_ok()
                    {
                        Some(String::from_utf16_lossy(
                            &path[..path.iter().position(|c| *c == 0).unwrap_or(path.len())],
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            let Some(path) = path else { continue };
            let file = std::path::Path::new(&path);
            if !file.is_absolute() || !seen.insert(path.to_lowercase()) {
                continue;
            }
            let Some(name) = file.file_name() else {
                continue;
            };
            let icon = destination_icon(&path, icon_size);
            out.push(Destination {
                name: name.to_string_lossy().into_owned(),
                path,
                icon,
            });
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

pub fn list(n: usize) -> Vec<(String, String)> {
    let Some(appdata) = std::env::var_os("APPDATA") else {
        return Vec::new();
    };
    let dir = PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Recent");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut links: Vec<(SystemTime, PathBuf)> = rd
        .flatten()
        .take(2000)
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("lnk"))
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    links.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out: Vec<(String, String)> = Vec::new();
    for (_, l) in links {
        if out.len() >= n {
            break;
        }
        let Some(target) = crate::pick::resolve_shortcut(&l.to_string_lossy()) else {
            continue;
        };
        let p = PathBuf::from(&target);
        if !p.is_file() || out.iter().any(|(_, t)| t.eq_ignore_ascii_case(&target)) {
            continue;
        }
        let name = p
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        out.push((name, target));
    }
    out
}
