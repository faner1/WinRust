//! Goto action execution: opening folders/files/apps and copying/moving to favorite folders.
use std::{
    env,
    path::{Path, PathBuf},
    ptr,
};
use windows_sys::Win32::{
    Foundation::HWND,
    Storage::FileSystem::GetFullPathNameW,
    UI::{
        Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL},
        Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW},
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
};
use winrust_common::tf;
use crate::{AfterTransfer, ComGuard, ST, desk, jobs, load, pins, start_fileop, tab_open, tab_select, w, warn, wm};
use super::{GotoAction, GotoEntry, config::{GotoItem, ItemKind, append_bookmark, open_config_file}};

/// Resolves forward slashes, `.`, and `..` segments via Win32 `GetFullPathNameW` (works on non-existent paths too).
pub(super) fn normalize_path(path: &Path) -> PathBuf {
    let wide = w(&path.to_string_lossy());
    let len = unsafe { GetFullPathNameW(wide.as_ptr(), 0, ptr::null_mut(), ptr::null_mut()) };
    if len == 0 { return path.to_path_buf(); }
    let mut buf = vec![0u16; len as usize + 1];
    let n = unsafe { GetFullPathNameW(wide.as_ptr(), buf.len() as u32, buf.as_mut_ptr(), ptr::null_mut()) };
    if n == 0 || n as usize >= buf.len() { return path.to_path_buf(); }
    PathBuf::from(String::from_utf16_lossy(&buf[..n as usize]))
}

pub(super) fn can_transfer_to(selection: &[PathBuf], dest: &Path, is_move: bool) -> bool {
    let dest_norm = normalize_path(dest);
    let sel_norm: Vec<PathBuf> = selection.iter().map(|p| normalize_path(p)).collect();
    if sel_norm.iter().any(|p| dest_norm.ancestors().any(|a| pins::same_path(a, p))) { return false; }
    if is_move && sel_norm.iter().all(|p| p.parent().is_some_and(|par| pins::same_path(par, &dest_norm))) { return false; }
    true
}

pub fn execute(h: HWND, id: u32, entries: &[GotoEntry], selection: &[PathBuf]) -> bool {
    let Some(entry) = entries.iter().find(|e| e.id == id) else { return false };
    match &entry.action {
        GotoAction::Open(item) => open_item(h, item),
        GotoAction::CopyTo(dest) => transfer_to(h, selection, dest, false),
        GotoAction::MoveTo(dest) => transfer_to(h, selection, dest, true),
        GotoAction::AddPath { path, group } => { let _ = append_bookmark(path, group); }
        GotoAction::OpenConfig => open_config_file(h),
    }
    true
}

fn not_found(h: HWND, target: &str) {
    let msg = tf!("Папка не найдена: {}", "Folder not found: {}", ar: "المجلد غير موجود: {}", ja: "フォルダーが見つかりません: {}", pt: "Pasta não encontrada: {}", zh: "找不到文件夹：{}", cs: "Složka nebyla nalezena: {}", es: "Carpeta no encontrada: {}", de: "Ordner nicht gefunden: {}", fr: "Dossier introuvable : {}", tr: "Klasör bulunamadı: {}", tw: "找不到資料夾：{}", ko: "폴더를 찾을 수 없습니다: {}", uk: "Теку не знайдено: {}", pl: "Nie znaleziono folderu: {}", target);
    warn(h, &msg);
}

/// Opens a network folder from Goto in a new tab (Ctrl): called on the window thread once the path was resolved.
pub fn open_tab(h: HWND, path: PathBuf) {
    tab_open(path);
    let idx = ST.with_borrow(|st| st.tabs.len().saturating_sub(1));
    tab_select(h, idx);
}

fn spawn_here(path: &Path) {
    if let Ok(exe) = env::current_exe() { let _ = std::process::Command::new(exe).arg(path).spawn(); }
}

enum RemoteKind { Dir, File, Missing(std::io::Error) }

/// What a network target turns out to be. `is_dir` asks the server, and only runs when the answer matters.
fn remote_kind(item: &GotoItem, is_dir: impl FnOnce() -> std::io::Result<bool>) -> RemoteKind {
    // a program entry with `admin` or arguments is launched as before
    if item.kind != ItemKind::Folder && (item.admin || !item.args.is_empty()) { return RemoteKind::File; }
    match is_dir() {
        Ok(true) => RemoteKind::Dir,
        Ok(false) => RemoteKind::File,
        Err(e) if item.kind == ItemKind::Folder => RemoteKind::Missing(e),
        Err(_) => RemoteKind::File, // a guessed file or app: let the launch report the failure
    }
}

/// Opens a path on another computer after asking its server off the window thread whether it is a folder or a file.
/// Blocks on an offline server; call it on a worker.
fn resolve_remote(h: HWND, item: &GotoItem, path: &Path, on_desk: bool, ctrl: bool, request: u32) {
    let target = normalize_path(path);
    match remote_kind(item, || std::fs::metadata(&target).map(|m| m.is_dir())) {
        RemoteKind::Dir if on_desk => spawn_here(&target),
        RemoteKind::Dir if ctrl => {
            if wm::NETWORK_NAV.is_live(request) { let _ = wm::GOTO_TAB.post(h as isize, target); }
        }
        RemoteKind::Dir => { let _ = wm::NET.post(h as isize, (request, target, Ok(()))); }
        RemoteKind::File => launch(h, item, &target),
        RemoteKind::Missing(_) if on_desk => spawn_here(&target),
        RemoteKind::Missing(e) => {
            if !wm::NETWORK_NAV.is_live(request) { return; }
            // a UNC share asks for a login; a mapped/verbatim path reports the failed probe without waiting again
            let result = if crate::is_unc_path(&target) { crate::connect_remote(h, &target) } else { Err(e) };
            if ctrl && result.is_ok() && wm::NETWORK_NAV.is_live(request) { let _ = wm::GOTO_TAB.post(h as isize, target); }
            else { let _ = wm::NET.post(h as isize, (request, target, result)); }
        }
    }
}

fn open_item(h: HWND, item: &GotoItem) {
    let path = PathBuf::from(&item.target);
    let remote = crate::finding::remote(&path);
    if item.kind == ItemKind::Folder && !remote {
        if !path.is_dir() { return not_found(h, &item.target); }
        let ctrl = unsafe { GetKeyState(VK_CONTROL as i32) } < 0;
        if desk() { spawn_here(&path); }
        else if ctrl { open_tab(h, path); }
        else { load(h, path); }
        return;
    }
    // a file or a program, or anything on another computer: ask/launch off the window thread
    let (hw, item) = (h as usize, item.clone()); // HWND is not Send
    let on_desk = desk();
    let ctrl = unsafe { GetKeyState(VK_CONTROL as i32) } < 0;
    // a network folder, or a `File` guessed from its name, may navigate; remote apps leave an ongoing navigation/search alone
    let may_navigate = remote && !on_desk && match item.kind {
        ItemKind::Folder => true,
        ItemKind::File => !item.admin && item.args.is_empty(),
        ItemKind::App => false,
    };
    let request = if may_navigate { wm::NETWORK_NAV.bump() } else { wm::NETWORK_NAV.current() };
    std::thread::spawn(move || {
        if remote { resolve_remote(hw as HWND, &item, &path, on_desk, ctrl, request); }
        else { launch(hw as HWND, &item, &path); }
    });
}

fn launch(h: HWND, item: &GotoItem, path: &Path) {
    let _com = unsafe { ComGuard::init_sta() };
    let verb = if item.admin { "runas" } else { "open" };
    let cwd = path.parent().filter(|p| p.is_dir()).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let (v, f, a, d) = (w(verb), w(&item.target), w(&item.args), w(&cwd));
    unsafe {
        let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
        sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        sei.fMask = SEE_MASK_NOASYNC; // this thread ends right after
        sei.hwnd = h;
        sei.lpVerb = v.as_ptr();
        sei.lpFile = f.as_ptr();
        sei.lpParameters = if item.args.is_empty() { ptr::null() } else { a.as_ptr() };
        sei.lpDirectory = if cwd.is_empty() { ptr::null() } else { d.as_ptr() };
        sei.nShow = SW_SHOWNORMAL;
        ShellExecuteExW(&mut sei);
    }
}

fn transfer_to(h: HWND, selection: &[PathBuf], dest: &Path, is_move: bool) {
    if selection.is_empty() || !can_transfer_to(selection, dest, is_move) { return; }
    let (selection, dest) = (selection.to_vec(), dest.to_path_buf());
    if !crate::finding::remote(&dest) { return finish_transfer(h, (dest.is_dir(), selection, dest, is_move)); }
    let hw = h as usize; // HWND is not Send
    std::thread::spawn(move || {
        let there = dest.is_dir(); // many seconds when that computer is offline
        let _ = wm::GOTO_TRANSFER.post(hw as isize, (there, selection, dest, is_move));
    });
}

/// The rest of "Copy to" / "Move to", on the window thread, once it is known whether the folder is there.
pub fn finish_transfer(h: HWND, (there, selection, dest, is_move): (bool, Vec<PathBuf>, PathBuf, bool)) {
    if !there { return not_found(h, &dest.to_string_lossy()); }
    let (selection, dest, dest_buf) = (selection.as_slice(), dest.as_path(), dest.clone());
    let fast = jobs::can_fast_copy(selection, dest)
        && !(is_move && selection.iter().all(|p| jobs::same_volume(p, dest)))
        && !jobs::clashes(selection, dest)
        && jobs::writable(dest);
    if fast && !jobs::busy() {
        jobs::copy(h as isize, selection.to_vec(), dest_buf, if is_move { Some(0) } else { None });
    } else {
        start_fileop(h, is_move, selection.to_vec(), dest_buf, 0, AfterTransfer::Refresh, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_copy_or_move_into_self_or_same_parent_including_unnormalized_paths() {
        let dir = PathBuf::from(r"C:\Work");
        let child = PathBuf::from(r"C:\Work\a.txt");
        assert!(!can_transfer_to(std::slice::from_ref(&dir), &dir, false));
        assert!(!can_transfer_to(std::slice::from_ref(&dir), Path::new(r"c:\work\sub"), false));
        assert!(!can_transfer_to(std::slice::from_ref(&dir), Path::new("C:/Work/Sub"), false));
        assert!(!can_transfer_to(std::slice::from_ref(&dir), Path::new(r"C:\Other\..\Work\Sub"), false));
        assert!(can_transfer_to(std::slice::from_ref(&child), &dir, false));
        assert!(!can_transfer_to(std::slice::from_ref(&child), Path::new(r"C:\Other\..\Work"), true));
        assert!(!can_transfer_to(std::slice::from_ref(&child), Path::new("c:/work"), true));
    }
}

#[cfg(test)]
mod remote_kind_tests {
    use super::*;

    fn item(kind: ItemKind, args: &str, admin: bool) -> GotoItem {
        GotoItem { group: Vec::new(), label: String::new(), target: String::new(), args: args.into(), admin, kind }
    }

    #[test]
    fn the_server_overrules_the_guess_from_the_name() {
        for kind in [ItemKind::Folder, ItemKind::File, ItemKind::App] {
            assert!(matches!(remote_kind(&item(kind, "", false), || Ok(true)), RemoteKind::Dir));
            assert!(matches!(remote_kind(&item(kind, "", false), || Ok(false)), RemoteKind::File));
        }
    }

    #[test]
    fn only_a_folder_that_does_not_answer_asks_for_a_login() {
        let gone = || Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(matches!(remote_kind(&item(ItemKind::Folder, "", false), gone), RemoteKind::Missing(_)));
        assert!(matches!(remote_kind(&item(ItemKind::File, "", false), gone), RemoteKind::File));
        assert!(matches!(remote_kind(&item(ItemKind::App, "", false), gone), RemoteKind::File));
    }

    #[test]
    fn a_program_with_admin_or_arguments_is_not_probed() {
        for it in [item(ItemKind::App, "-x", false), item(ItemKind::File, "", true)] {
            assert!(matches!(remote_kind(&it, || panic!("asked the server")), RemoteKind::File));
        }
    }
}
