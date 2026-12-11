//! The library delete dialog can also recycle originals on hosts with a native recycle service.
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use lightcraft_catalog::{Photo, PhotoId};
use serde_json::{Value, json};

use crate::LightcraftApp;

pub(crate) const LABEL: &str = "Also move original files to the Windows Recycle Bin";

pub(crate) struct DeletePlan {
    generation: u64,
    targets: BTreeMap<PhotoId, Option<String>>,
    pub(crate) offer_recycling: bool,
    pub(crate) checked: bool,
}

impl DeletePlan {
    pub(crate) fn new(app: &LightcraftApp) -> Self {
        let targets: BTreeMap<_, _> = app
            .session
            .selected()
            .into_iter()
            .filter_map(|id| app.session.catalog.photo(id))
            .filter(|p| !p.deleted)
            .map(|p| (p.id, p.library_file().filter(|_| p.copy_of.is_none()).map(str::to_owned)))
            .collect();
        let offer_recycling = app.services.recycle_original.is_some() && targets.values().any(Option::is_some);
        Self { generation: app.session.library_generation(), targets, offer_recycling, checked: offer_recycling && app.ui.settings.recycle_originals }
    }
}

fn path_key(path: &str) -> String {
    path.replace('/', "\\").to_lowercase()
}

fn verify_original(photo: &Photo, path: &str) -> Result<(), String> {
    let file = Path::new(path);
    if !file.is_absolute() || !lightcraft_engine::import::is_supported(file) {
        return Err(crate::i18n::tr("The original must be a photo file with an absolute path.").to_string());
    }
    let meta = std::fs::symlink_metadata(file).map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() || (photo.file_size != 0 && photo.file_size != meta.len()) {
        return Err(crate::i18n::tr("The original file has changed.").to_string());
    }
    use lightcraft_engine::cmd::missing::{file_hash, stored_hash};
    if let Some(expected) = stored_hash(photo)
        && file_hash(path).as_deref() != Some(expected)
    {
        return Err(crate::i18n::tr("The original file has changed.").to_string());
    }
    Ok(())
}

pub(crate) fn confirm(app: &mut LightcraftApp) -> Result<Value, String> {
    let current = DeletePlan::new(app);
    let plan = app.caches.delete_plan.take().ok_or_else(|| crate::i18n::tr("Select the photos again.").to_string())?;
    if plan.generation != current.generation || plan.targets != current.targets {
        return Err(crate::i18n::tr("Select the photos again.").to_string());
    }
    if plan.offer_recycling {
        app.ui.settings.recycle_originals = plan.checked;
    }
    if !plan.checked {
        return app.run("photo.delete", json!({"ids": plan.targets.keys().collect::<Vec<_>>()}));
    }
    let recycle = app.services.recycle_original.as_mut().ok_or_else(|| crate::i18n::tr("The Recycle Bin is unavailable.").to_string())?;
    let shared: HashSet<_> =
        app.session.catalog.photos().filter(|p| !plan.targets.contains_key(&p.id)).filter_map(|p| p.library_file().map(path_key)).collect();
    let mut outcomes = BTreeMap::new();
    let mut completed = Vec::new();
    let mut errors = Vec::new();
    for (id, path) in &plan.targets {
        let Some(path) = path else {
            completed.push(*id);
            continue;
        };
        let key = path_key(path);
        let result = outcomes.entry(key.clone()).or_insert_with(|| {
            if shared.contains(&key) {
                return Err(crate::i18n::tr("Another library photo uses this original.").to_string());
            }
            let photo = app.session.catalog.photo(*id).ok_or_else(|| crate::i18n::tr("Select the photos again.").to_string())?;
            verify_original(photo, path)?;
            recycle(path)
        });
        match result {
            Ok(()) => completed.push(*id),
            Err(e) => errors.push(format!("{path}: {e}")),
        }
    }
    let r = if completed.is_empty() { json!({"changed": 0}) } else { app.run("photo.delete", json!({"ids":completed}))? };
    match errors.first() {
        None => Ok(r),
        Some(first) => Err(crate::i18n::tr_format!("Could not recycle {count} photo(s). {first}", count = errors.len(), first = first)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_catalog::{Op, Source};
    use std::io::Write;

    #[test]
    fn recycle_failure_keeps_the_photo_and_remembers_the_confirmed_choice() -> Result<(), Box<dyn std::error::Error>> {
        let mut session = lightcraft_engine::Session::with_demo();
        let mut photo = (**session.catalog.photos().next().ok_or("missing demo photo")?).clone();
        let id = session.catalog.alloc_photo_id();
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!("LightCraft-delete-dialog-{unique}.jpg"));
        let mut file = std::fs::File::create_new(&path)?;
        file.write_all(b"test")?;
        drop(file);
        photo.id = id;
        photo.source = Source::File { path: path.to_string_lossy().into_owned() };
        photo.content_hash = None;
        photo.file_size = 4;
        session.commit("Import", Op::AddPhoto { photo: Box::new(photo) })?;
        session.execute("library.select", &json!({"ids":[id]}))?;
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let observed = calls.clone();
        let mut app = LightcraftApp::new(
            session,
            crate::Services {
                recycle_original: Some(Box::new(move |_| {
                    observed.set(observed.get() + 1);
                    Err("unavailable".into())
                })),
                ..Default::default()
            },
        );
        let mut plan = DeletePlan::new(&app);
        assert!(plan.offer_recycling && !plan.checked);
        plan.checked = true;
        app.caches.delete_plan = Some(plan);
        assert!(confirm(&mut app).is_err());
        assert_eq!(calls.get(), 1);
        assert!(!app.session.catalog.photo(id).ok_or("missing catalog entry")?.deleted);
        let mut next = DeletePlan::new(&app);
        assert!(next.checked);
        next.checked = false;
        app.caches.delete_plan = Some(next);
        confirm(&mut app)?;
        assert!(app.session.catalog.photo(id).ok_or("missing catalog entry")?.deleted);
        assert!(!app.ui.settings.recycle_originals);
        assert_eq!(calls.get(), 1);
        assert!(path.try_exists()?);
        std::fs::remove_file(path)?;
        Ok(())
    }
}
