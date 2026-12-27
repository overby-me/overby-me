//! Everything on this system that can be updated on its own, for the Varlink interface: the host, its components, and
//! disk images.

use std::collections::BTreeSet;

use sd_basic::image_policy::ImagePolicy;
use sd_basic::os_util::ImageClass;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::{Errno, Result, log_debug};
use sd_machine_shared::discover_image::{Image, ImageType, image_discover, image_is_host};

use crate::sysupdate_target::{TargetClass, TargetIdentifier};

use super::context::{
    Context, ReadDefinitionsFlags, context_has_default_component, context_list_components,
    context_load_offline,
};

/// mstack images are not supported yet.
fn image_type_can_sysupdate(image_type: ImageType) -> bool {
    matches!(
        image_type,
        ImageType::Directory | ImageType::Subvolume | ImageType::Raw | ImageType::Block
    )
}

fn context_load_paths_from_image(c: &mut Context, image: &Image) {
    let path = Some(image.path.clone());
    match image.image_type {
        ImageType::Directory | ImageType::Subvolume => c.root = path,
        ImageType::Raw | ImageType::Block | ImageType::Mstack => c.image = path,
    }
}

/// Whether there are definitions in the image, apart from those of components.
fn image_has_default_component(
    image: &Image,
    verify: Option<bool>,
    image_policy: Option<&ImagePolicy>,
    read_only: bool,
) -> Result<bool> {
    // All of this happens in a context of its own.
    let mut c = Context {
        verify,
        offline: true,
        image_policy: image_policy.cloned(),
        ..Context::default()
    };
    context_load_paths_from_image(&mut c, image);
    context_load_offline(&mut c, read_only, ReadDefinitionsFlags::empty())?;
    context_list_components(&c)?;
    let have = context_has_default_component(&c);
    if !have {
        log_debug!(
            "Skipping {} because it has no default component",
            image.path
        );
    }
    Ok(have)
}

/// The images of a class that may be targets. The host is one in another way.
fn discover(class: ImageClass) -> Result<impl Iterator<Item = Image>> {
    let images = image_discover(Some(RuntimeScope::System), class, None)?;
    Ok(images
        .into_values()
        .filter(|i| !image_is_host(i) && image_type_can_sysupdate(i.image_type)))
}

/// In the order of the reply.
pub fn context_enumerate_targets(c: &Context) -> Result<BTreeSet<TargetIdentifier>> {
    let mut targets = BTreeSet::new();
    for (class, image_class) in TargetClass::ALL
        .iter()
        .filter_map(|class| Some((*class, class.image_class()?)))
    {
        for image in discover(image_class)? {
            if image_has_default_component(&image, c.verify, c.image_policy.as_ref(), true)? {
                targets.insert(TargetIdentifier {
                    class,
                    name: Some(image.name),
                });
            }
        }
    }

    let component_names = context_list_components(c)?;
    if context_has_default_component(c) {
        targets.insert(TargetIdentifier {
            class: TargetClass::Host,
            name: None,
        });
    }
    targets.extend(component_names.into_iter().map(|name| TargetIdentifier {
        class: TargetClass::Component,
        name: Some(name),
    }));
    Ok(targets)
}

/// Lets the context work on a target. The client may have named one that does not exist, or that it has no business with,
/// so only those are accepted that we find ourselves. `ENOENT` for others.
pub fn context_load_paths_from_target(c: &mut Context, target: &TargetIdentifier) -> Result {
    let name = target.name.as_deref().unwrap_or_default();
    let Some(image_class) = target.class.image_class() else {
        if target.class == TargetClass::Component {
            if !context_list_components(c)?.iter().any(|n| n == name) {
                return Err(Errno::ENOENT);
            }
            c.component = Some(name.to_string());
        }
        return Ok(());
    };
    for image in discover(image_class)?.filter(|i| i.name == name) {
        if image_has_default_component(&image, c.verify, c.image_policy.as_ref(), false)? {
            context_load_paths_from_image(c, &image);
            return Ok(());
        }
    }
    Err(Errno::ENOENT)
}
