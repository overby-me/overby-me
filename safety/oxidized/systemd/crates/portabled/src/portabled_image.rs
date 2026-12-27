//! src/portable/portabled-image.c: the images that we looked at, until there is nothing else to do.

use std::cell::RefCell;
use std::rc::Rc;

use sd_basic::os_util::ImageClass;
use sd_basic::{Errno, Result};
use sd_event::{Enabled, PRIORITY_IDLE};
use sd_machine_shared::discover_image::{Image, image_discover};

use crate::{CachedImage, Manager};

pub fn manager_image_cache_get(m: &Manager, name_or_path: &str) -> Option<CachedImage> {
    m.image_cache.get(name_or_path).cloned()
}

fn manager_image_cache_initialize(m: &mut Manager) -> Result {
    let source = match m.image_cache_defer_event {
        Some(source) => source,
        None => {
            let event = &mut m.daemon.event;
            let source = event.add_defer(Rc::new(|m: &mut Manager, _, _| {
                m.image_cache.clear();
                Ok(())
            }))?;
            event.set_priority(source, PRIORITY_IDLE)?;
            *m.image_cache_defer_event.insert(source)
        }
    };
    m.daemon.event.set_enabled(source, Enabled::OneShot)
}

/// Fails if there is another one with the same path or name.
pub fn manager_image_cache_add(m: &mut Manager, image: Image) -> Result<CachedImage> {
    manager_image_cache_initialize(m)?;
    if m.image_cache.contains_key(&image.path) {
        return Err(Errno::EEXIST);
    }
    let (path, name) = (
        image.path.clone(),
        image.discoverable.then(|| image.name.clone()),
    );
    let image = Rc::new(RefCell::new(image));
    m.image_cache.insert(path, image.clone());
    if let Some(name) = name {
        if m.image_cache.contains_key(&name) {
            return Err(Errno::EEXIST);
        }
        m.image_cache.insert(name, image.clone());
    }
    Ok(image)
}

pub fn manager_image_cache_discover(m: &mut Manager) -> Result<Vec<Image>> {
    let images = image_discover(Some(m.runtime_scope), ImageClass::Portable, None)?;
    for image in images.values() {
        let _ = manager_image_cache_add(m, image.clone());
    }
    Ok(images.into_values().collect())
}
