//! Asset source: Orrery's own icons, the Kubernetes resource icons (tinted to
//! Orrery's kind pills, see `assets/icons/k8s/README.md`) and gpui-kit's
//! Lucide catalog.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::assets::AllAssets;
use gpui_kit::{
    App, AssetSource, DevicePixels, Global, Pixels, RenderImage, Result, SharedString, SvgSize, px,
    size,
};

pub const ORBIT_ICON: &str = "orrery/orbit.svg";

/// Kubernetes resource icons by API group and kind, with their asset path.
/// Kinds without one (events, leases, webhooks, Flux, Helm releases, custom
/// resources, ...) show none.
const KIND_ICONS: [(&str, &str, &str, &[u8]); 25] = {
    macro_rules! icon {
        ($group:literal, $kind:literal, $file:literal) => {
            (
                $group,
                $kind,
                concat!("k8s/", $file, ".svg"),
                include_bytes!(concat!("../assets/icons/k8s/", $file, ".svg")),
            )
        };
    }
    [
        icon!("", "Pod", "pod"),
        icon!("apps", "Deployment", "deploy"),
        icon!("apps", "ReplicaSet", "rs"),
        icon!("apps", "DaemonSet", "ds"),
        icon!("apps", "StatefulSet", "sts"),
        icon!("batch", "Job", "job"),
        icon!("batch", "CronJob", "cronjob"),
        icon!("", "Node", "node"),
        icon!("", "Namespace", "ns"),
        icon!("", "Service", "svc"),
        icon!("networking.k8s.io", "Ingress", "ing"),
        icon!("discovery.k8s.io", "EndpointSlice", "ep"),
        icon!("networking.k8s.io", "NetworkPolicy", "netpol"),
        icon!("", "ConfigMap", "cm"),
        icon!("", "Secret", "secret"),
        icon!("autoscaling", "HorizontalPodAutoscaler", "hpa"),
        icon!("", "PersistentVolumeClaim", "pvc"),
        icon!("", "PersistentVolume", "pv"),
        icon!("storage.k8s.io", "StorageClass", "sc"),
        icon!("", "ServiceAccount", "sa"),
        icon!("rbac.authorization.k8s.io", "Role", "role"),
        icon!("rbac.authorization.k8s.io", "ClusterRole", "c-role"),
        icon!("rbac.authorization.k8s.io", "RoleBinding", "rb"),
        icon!("rbac.authorization.k8s.io", "ClusterRoleBinding", "crb"),
        icon!("apiextensions.k8s.io", "CustomResourceDefinition", "crd"),
    ]
};

/// The asset path of the icon for `kind` of API `group` (`""` for core), if
/// there is one. For use with `img()`, which keeps the icon's two colours.
pub fn kind_icon(group: &str, kind: &str) -> Option<&'static str> {
    KIND_ICONS
        .iter()
        .find(|(g, k, _, _)| *g == group && *k == kind)
        .map(|(_, _, path, _)| *path)
}

/// Kind icons rasterised at the size they are drawn, by (asset path, device
/// pixels). `img()` would rasterise an SVG at twice its own size (about 136
/// pixels for these) and leave the GPU to shrink that, which blurs it.
#[derive(Default)]
struct IconImages(HashMap<(&'static str, i32), Option<Arc<RenderImage>>>);

impl Global for IconImages {}

/// The device pixels to rasterise an icon meant to be `logical` pixels wide
/// in a window of `scale` at, and the logical size that shows them 1:1. Sizes
/// go in steps of 4 device pixels: a graph's zoom (up to 2, so 112 pixels on
/// a 2x screen) then makes at most 28 sizes of each icon, about 12 MB for
/// all of them at worst, which the cache keeps for good.
fn icon_size(logical: f32, scale: f32) -> (i32, Pixels) {
    let device = ((logical * scale / 4.).round() as i32).max(1) * 4;
    (device, px(device as f32 / scale))
}

/// The kind icon at `path` as an image to draw about `logical` pixels wide
/// in a window of `scale`, with the size to draw it at (within 2 device
/// pixels of `logical`) so that it is not scaled again.
pub fn icon_image(
    path: &'static str,
    logical: f32,
    scale: f32,
    cx: &mut App,
) -> Option<(Arc<RenderImage>, Pixels)> {
    let (device, draw) = icon_size(logical, scale);
    let image = cx
        .default_global::<IconImages>()
        .0
        .get(&(path, device))
        .cloned()
        .unwrap_or_else(|| rasterise(path, device, cx))?;
    Some((image, draw))
}

fn rasterise(path: &'static str, device: i32, cx: &mut App) -> Option<Arc<RenderImage>> {
    let (_, _, _, bytes) = KIND_ICONS.iter().find(|(_, _, p, _)| *p == path)?;
    let renderer = cx.svg_renderer();
    let image = renderer
        .parse_svg(bytes)
        .and_then(|svg| {
            let px = DevicePixels(device);
            renderer.render_parsed(&svg, SvgSize::Size(size(px, px)))
        })
        .inspect_err(|e| tracing::warn!("kind icon {path}: {e}"))
        .ok();
    cx.default_global::<IconImages>()
        .0
        .insert((path, device), image.clone());
    image
}

pub struct OrreryAssets;

impl AssetSource for OrreryAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match path {
            ORBIT_ICON => Ok(Some(Cow::Borrowed(include_bytes!(
                "../assets/icons/orrery-orbit.svg"
            )))),
            _ => match KIND_ICONS.iter().find(|(_, _, p, _)| *p == path) {
                Some((_, _, _, bytes)) => Ok(Some(Cow::Borrowed(bytes))),
                None => AllAssets.load(path),
            },
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = AllAssets.list(path)?;
        paths.extend(
            KIND_ICONS
                .iter()
                .filter(|(_, _, p, _)| p.starts_with(path))
                .map(|(_, _, p, _)| SharedString::from(*p)),
        );
        Ok(paths)
    }
}

/// The icon for objects of `kind`. Helm releases have none: they are stored
/// as Secrets, which their API group and kind name say.
pub fn object_icon(kind: orrery_core::Kind) -> Option<&'static str> {
    if kind == orrery_core::Kind::HelmChartRelease {
        return None;
    }
    let (group, name) = kind.group_kind();
    kind_icon(group, name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use orrery_core::Kind;

    #[test]
    fn every_kind_icon_is_embedded_and_named_for_a_real_kind() {
        for (group, kind, path, bytes) in KIND_ICONS {
            assert!(bytes.starts_with(b"<svg"), "{path}");
            assert_eq!(
                OrreryAssets.load(path).unwrap().as_deref(),
                Some(bytes),
                "{path}"
            );
            assert!(OrreryAssets.list("k8s/").unwrap().iter().any(|p| p == path));
            // Spelled as Orrery's kinds are, so lookups find them.
            assert!(
                Kind::ALL
                    .iter()
                    .any(|k| k.meta().group == group && k.meta().kind == kind),
                "{group}/{kind}"
            );
        }
        assert_eq!(kind_icon("apps", "Deployment"), Some("k8s/deploy.svg"));
        assert_eq!(kind_icon("", "Pod"), Some("k8s/pod.svg"));
        // Same name, other group: a custom resource, no icon.
        assert_eq!(kind_icon("example.com", "Service"), None);
        assert_eq!(
            kind_icon("kustomize.toolkit.fluxcd.io", "Kustomization"),
            None
        );
        assert_eq!(object_icon(Kind::Secret), Some("k8s/secret.svg"));
        assert_eq!(object_icon(Kind::HelmChartRelease), None);
        assert_eq!(object_icon(Kind::Kustomization), None);
    }

    /// The notices shipped in every package carry the licence of each
    /// bundled work, word for word, and Orrery's own licence is the one the
    /// Kubernetes icons are under.
    #[test]
    fn packaged_notices_carry_every_bundled_licence() {
        let notices = include_str!("../../../packaging/THIRD-PARTY-NOTICES.txt");
        for licence in [
            include_str!("../assets/fonts/Inter-LICENSE.txt"),
            include_str!("../assets/fonts/JetBrainsMono-OFL.txt"),
        ] {
            assert!(notices.contains(licence.trim_end()));
        }
        // Lucide's icons come through gpui-kit-assets; its licence is kept
        // beside the other asset licences.
        assert!(notices.contains(include_str!("../assets/icons/Lucide-LICENSE.txt").trim_end()));
        assert_eq!(
            include_str!("../../../LICENSE"),
            include_str!("../assets/icons/k8s/LICENSE")
        );
    }

    #[test]
    fn icons_are_drawn_at_the_size_they_were_rasterised() {
        for scale in [1., 1.25, 1.5, 2.] {
            for zoom in [0.25, 0.6, 0.9, 1., 1.3, 2.] {
                let logical = 28. * zoom;
                let (device, draw) = icon_size(logical, scale);
                assert_eq!(device % 4, 0);
                assert!((f32::from(draw) * scale - device as f32).abs() < 1e-3);
                assert!(
                    (device as f32 - logical * scale).abs() <= 2.,
                    "{logical} x{scale}"
                );
            }
        }
        assert_eq!(icon_size(28., 1.), (28, px(28.)));
        assert_eq!(icon_size(30., 1.).0, 32);
    }
}
