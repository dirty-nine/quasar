//! The Windows "Choose" dialog. Tauri's dialog plugin reports a pick from a
//! phone (a device with no drive letter) as if the user had cancelled, so
//! quasar asks Windows itself and can tell the two apart.

use windows::core::{Result, HRESULT, HSTRING, PWSTR};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, IShellItem, FOS_ALLOWMULTISELECT, FOS_PICKFOLDERS, SIGDN_FILESYSPATH};

const TYPES: &str = "*.jpg;*.jpeg;*.png;*.webp;*.heic;*.heif;*.tif;*.tiff;*.bmp;*.mp4;*.mov;*.m4v;*.mkv;*.avi;*.webm";

#[derive(Debug, PartialEq)]
pub enum Picked {
    /// Chosen paths; empty when the user cancelled.
    Paths(Vec<String>),
    /// Something with no path on this PC, such as a file on a phone.
    NotOnThisPc,
}

/// Shows the dialog for one folder, or for one or many photos and videos.
/// Runs on its own thread, which the dialog needs to itself.
pub fn pick(owner: isize, folder: bool) -> Result<Picked> {
    std::thread::spawn(move || unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let picked = show(HWND(owner as *mut _), folder);
        CoUninitialize();
        picked
    })
    .join()
    .unwrap_or_else(|p| std::panic::resume_unwind(p))
}

unsafe fn show(owner: HWND, folder: bool) -> Result<Picked> {
    let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
    if folder {
        dialog.SetTitle(&HSTRING::from("Choose a folder to compress"))?;
        dialog.SetOptions(FOS_PICKFOLDERS)?;
    } else {
        dialog.SetTitle(&HSTRING::from("Choose photos and videos to compress"))?;
        let (name, types, all, any) = (HSTRING::from("Photos and videos"), HSTRING::from(TYPES), HSTRING::from("All files"), HSTRING::from("*.*"));
        dialog.SetFileTypes(&[
            COMDLG_FILTERSPEC { pszName: windows::core::PCWSTR(name.as_ptr()), pszSpec: windows::core::PCWSTR(types.as_ptr()) },
            COMDLG_FILTERSPEC { pszName: windows::core::PCWSTR(all.as_ptr()), pszSpec: windows::core::PCWSTR(any.as_ptr()) },
        ])?;
        dialog.SetOptions(FOS_ALLOWMULTISELECT)?;
    }
    if let Err(e) = dialog.Show(Some(owner)) {
        return if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) { Ok(Picked::Paths(Vec::new())) } else { Err(e) };
    }
    let items = dialog.GetResults()?;
    let items = (0..items.GetCount()?).map(|i| items.GetItemAt(i)).collect::<Result<Vec<_>>>()?;
    Ok(paths_of(&items))
}

/// One item without a path spoils the pick: never work on just part of it.
unsafe fn paths_of(items: &[IShellItem]) -> Picked {
    let paths: Option<Vec<String>> = items.iter().map(|i| path_of(i)).collect();
    paths.map_or(Picked::NotOnThisPc, Picked::Paths)
}

unsafe fn path_of(item: &IShellItem) -> Option<String> {
    let raw: PWSTR = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
    let path = raw.to_string().ok();
    CoTaskMemFree(Some(raw.0 as _));
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Shell::SHCreateItemFromParsingName;

    unsafe fn item(name: &str) -> IShellItem {
        SHCreateItemFromParsingName(&HSTRING::from(name), None).unwrap()
    }

    #[test]
    fn items_without_a_path_on_this_pc_are_reported_not_dropped() {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
            // "This PC" is a place in Explorer with no path, like a phone.
            let this_pc = "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}";
            assert_eq!(paths_of(&[item(&exe)]), Picked::Paths(vec![exe.clone()]));
            assert_eq!(paths_of(&[item(this_pc)]), Picked::NotOnThisPc);
            assert_eq!(paths_of(&[item(&exe), item(this_pc)]), Picked::NotOnThisPc);
            CoUninitialize();
        }
    }
}
