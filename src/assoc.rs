//! 把 图+ 写进 Windows 的「打开方式 / 默认应用」候选。
//! 已有默认程序的扩展名不会被改掉；没有默认程序的扩展名（如 .sssp）会直接由图+ 打开。

use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, RegType};
use winreg::{RegKey, RegValue};

/// 右键「打开方式」里要出现的格式：看图支持的 + 压缩包 + 画稿。
pub const EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "jfif", "png", "webp", "gif", "bmp", "tif", "tiff", "avif", "tga", "jp2", "qoi",
    "psd", "sai", "sai2", "sssp", "zip", "cbz", "cbr", "7z", "cb7",
];

const APP_NAME: &str = "图+ · Pic+";
const PROG_ID: &str = "PicPlus.Image";

pub fn associate() -> Result<usize, String> {
    let exe = std::env::current_exe().map_err(|e| format!("找不到当前程序路径：{e}"))?;
    let exe_path = exe.to_string_lossy().to_string();
    let exe_name = exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("PicPlus.exe")
        .to_string();

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (classes, _) = hkcu
        .create_subkey("Software\\Classes")
        .map_err(|e| format!("打开 HKCU\\Software\\Classes 失败：{e}"))?;

    // 早期版本用 comicpp.exe 注册过。现在一律用实际文件名，避免右键菜单还显示旧 exe 名。
    let key_name = exe_name.clone();
    if key_name != "comicpp.exe" {
        if let Ok(old) = classes.open_subkey("Applications\\comicpp.exe") {
            let points_to_us = old
                .open_subkey("shell\\open\\command")
                .and_then(|cmd| cmd.get_value::<String, _>(""))
                .map(|command| command.contains("comic++"))
                .unwrap_or(false);
            if points_to_us {
                let _ = classes.delete_subkey_all("Applications\\comicpp.exe");
            }
        }
        remove_legacy_open_with(&hkcu);
    }

    let (app, _) = classes
        .create_subkey(format!("Applications\\{key_name}"))
        .map_err(|e| format!("写 Applications 键失败：{e}"))?;
    let _ = app.set_value("FriendlyAppName", &APP_NAME);
    let _ = app.set_value("DefaultIcon", &format!("\"{exe_path}\",0"));
    if let Ok((cmd, _)) = app.create_subkey("shell\\open\\command") {
        let _ = cmd.set_value("", &format!("\"{exe_path}\" \"%1\""));
    }
    if let Ok((supported, _)) = app.create_subkey("SupportedTypes") {
        for ext in EXTENSIONS {
            let _ = supported.set_value(&format!(".{ext}"), &"");
        }
    }

    // 每个扩展名登记 ProgID：右键「打开方式」里图+ 会成为可选应用，
    // 对没有默认程序的扩展名（例如 .sssp）系统会直接把它当默认应用，
    // 从而不再只显示「仅一次」。已有默认程序的扩展名不会被改掉。
    for ext in EXTENSIONS {
        if let Ok((ext_key, _)) = classes.create_subkey(format!(".{ext}")) {
            if let Ok((progids, _)) = ext_key.create_subkey("OpenWithProgids") {
                let _ = progids.set_raw_value(
                    PROG_ID,
                    &RegValue { vtype: RegType::REG_NONE, bytes: Vec::new() },
                );
            }
        }
    }

    // ProgID：默认应用页面里显示的名字与图标
    if let Ok((prog, _)) = classes.create_subkey(PROG_ID) {
        let _ = prog.set_value("", &"Pic+ 图片 / 画稿");
        let _ = prog.set_value("FriendlyTypeName", &"Pic+ 图片 / 画稿");
        if let Ok((icon, _)) = prog.create_subkey("DefaultIcon") {
            let _ = icon.set_value("", &format!("\"{exe_path}\",0"));
        }
        if let Ok((cmd, _)) = prog.create_subkey("shell\\open\\command") {
            let _ = cmd.set_value("", &format!("\"{exe_path}\" \"%1\""));
        }
    }

    // 默认应用（设置 → 默认应用）里的条目
    let capabilities = format!("Software\\Classes\\{PROG_ID}.Capabilities");
    if let Ok((registered, _)) = hkcu.create_subkey("Software\\RegisteredApplications") {
        let _ = registered.set_value("Pic+", &capabilities);
    }
    if let Ok((cap, _)) = hkcu.create_subkey(&format!("Software\\Classes\\{PROG_ID}.Capabilities")) {
        let _ = cap.set_value("ApplicationName", &APP_NAME);
        let _ = cap.set_value("ApplicationDescription", &"轻量图片 / 画稿 / 漫画查看器");
        let _ = cap.set_value("ApplicationIcon", &format!("\"{exe_path}\",0"));
        if let Ok((files, _)) = cap.create_subkey("FileAssociations") {
            for ext in EXTENSIONS {
                let _ = files.set_value(&format!(".{ext}"), &PROG_ID);
            }
        }
    }

    notify_shell();
    Ok(EXTENSIONS.len())
}

fn remove_legacy_open_with(hkcu: &RegKey) {
    const LEGACY: &str = "comicpp.exe";
    for ext in EXTENSIONS {
        let path = format!(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\.{ext}\\OpenWithList"
        );
        let Ok(list) = hkcu.open_subkey_with_flags(&path, KEY_READ | KEY_WRITE) else {
            continue;
        };
        let mru = list.get_value::<String, _>("MRUList").unwrap_or_default();
        let mut kept = String::new();
        let mut changed = false;
        for letter in mru.chars() {
            let name = letter.to_string();
            match list.get_value::<String, _>(&name) {
                Ok(value) if value.eq_ignore_ascii_case(LEGACY) => {
                    let _ = list.delete_value(&name);
                    changed = true;
                }
                Ok(_) => kept.push(letter),
                Err(_) => {}
            }
        }
        for (name, _) in list.enum_values().flatten() {
            if name == "MRUList" {
                continue;
            }
            if let Ok(value) = list.get_value::<String, _>(&name) {
                if value.eq_ignore_ascii_case(LEGACY) {
                    let _ = list.delete_value(&name);
                    changed = true;
                }
            }
        }
        if changed {
            let _ = list.set_value("MRUList", &kept);
        }
    }
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHChangeNotify(
        event: i32,
        flags: u32,
        item1: *const core::ffi::c_void,
        item2: *const core::ffi::c_void,
    );
}

fn notify_shell() {
    const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
    const SHCNF_IDLIST: u32 = 0;
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED,
            SHCNF_IDLIST,
            core::ptr::null(),
            core::ptr::null(),
        );
    }
}
