//! Move a single regular file to the shell Recycle Bin, refusing a permanent delete.
use std::{cell::Cell, path::Path, rc::Rc};
use winsafe::{self as w, co, prelude::*};

pub(crate) fn original(path: &str) -> Result<(), String> {
    let path = path.to_owned();
    std::thread::Builder::new()
        .name("recycle-photo".into())
        .spawn(move || recycle(&path).map_err(|e| e.to_string()))
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|_| "Recycle Bin worker stopped".to_string())?
}

fn recycle(path: &str) -> w::AnyResult<()> {
    let file = Path::new(path);
    if !file.is_absolute() || !file.symlink_metadata()?.file_type().is_file() || !lightcraft_engine::import::is_supported(file) {
        return Err("Expected an original photo file".into());
    }
    let _apartment = w::CoInitializeEx(co::COINIT::APARTMENTTHREADED | co::COINIT::DISABLE_OLE1DDE)?;
    let op = w::CoCreateInstance::<w::IFileOperation>(&co::CLSID::FileOperation, None::<&w::IUnknown>, co::CLSCTX::INPROC_SERVER)?;
    let item = w::SHCreateItemFromParsingName::<w::IShellItem>(path, None::<&w::IBindCtx>)?;
    let sink = w::IFileOperationProgressSink::new_impl();
    sink.PreDeleteItem(|flags, _| if flags.has(co::TSF::DELETE_RECYCLE_IF_POSSIBLE) { Ok(()) } else { Err(co::HRESULT::E_ABORT.into()) });
    let status = Rc::new(Cell::new(None));
    let observed = Rc::clone(&status);
    // The shell can return a success status without a new IShellItem, even when the file is in the bin.
    sink.PostDeleteItem(move |_, _, hr, _| {
        observed.set(Some(hr));
        Ok(())
    });
    op.SetOperationFlags(co::FOF::ALLOWUNDO | co::FOF::NO_UI | co::FOF::NO_CONNECTED_ELEMENTS | co::FOF::NORECURSION)?;
    op.DeleteItem(&item, Some(&sink))?;
    op.PerformOperations()?;
    if let Some(hr) = status.get()
        && (hr.raw() as i32) < 0
    {
        return Err(hr.into());
    }
    if op.GetAnyOperationsAborted()? || status.get().is_none() || file.try_exists()? {
        return Err("Windows could not move this file to the Recycle Bin".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycle_a_new_scratch_photo_through_the_windows_shell() -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!("LightCraft-recycle-test-{}-{unique}.jpg", std::process::id()));
        let mut file = std::fs::File::create_new(&path)?;
        file.write_all(b"LightCraft Recycle Bin test")?;
        drop(file);
        original(path.to_str().ok_or("invalid test path")?)?;
        assert!(!path.try_exists()?);
        Ok(())
    }
}
