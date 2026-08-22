/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Getting painted SVG pixels to the compositor.
//!
//! The rasterization path never needed this: it hands a `data:` URL to the
//! image cache, which rasterizes with resvg and registers the result. The
//! native path paints in layout, so layout has to own the `ImageKey`.
//!
//! # Why this is split in two
//!
//! `CrossProcessPaintApi` holds `Cell`s and is therefore `!Sync`, while
//! `LayoutContext` must be `Sync` because layout runs in parallel. So the
//! upload cannot happen where the pixels are produced. It is split along that
//! line:
//!
//! * **Allocation and rendering** happen during fragment construction, on
//!   whatever layout thread got there. Neither needs the paint API — keys come
//!   from [`ImageCache::get_image_key`], which pops a pre-filled pool and only
//!   falls back to IPC when it is empty, and rendering is pure.
//! * **Upload** is queued and drained on the layout thread between tree
//!   building and display-list construction, which is the same shape as the
//!   existing `pending_rasterization_images` queue.
//!
//! Because the key is allocated up front rather than at upload time, the
//! fragment carries a real key on the first frame — no blank paint followed by
//! a second reflow, which is how the rasterization path behaves.
//!
//! Keys are cached per node and reused. An upload is queued only when the
//! scene's content hash or its device size changes, so a reflow that does not
//! touch an SVG costs nothing and an animating one costs exactly one upload
//! per changed frame.

use std::collections::HashMap;

use kurbo::Affine;
use net_traits::image_cache::ImageCache;
use paint_api::{CrossProcessPaintApi, SerializableImageData};
use parking_lot::Mutex;
use servo_base::generic_channel::GenericSharedMemory;
use style::dom::OpaqueNode;
use webrender_api::units::DeviceIntSize;
use webrender_api::{ImageDescriptor, ImageDescriptorFlags, ImageFormat, ImageKey};

use super::render;
use super::scene::{SVGTree, content_hash};

/// What was registered for a node last time.
#[derive(Clone, Copy)]
struct Registration {
    key: ImageKey,
    size: (u16, u16),
    hash: u64,
}

/// An upload waiting to be handed to the compositor on the layout thread.
pub(crate) struct PendingSVGPaint {
    key: ImageKey,
    descriptor: ImageDescriptor,
    data: SerializableImageData,
    /// Whether the compositor has seen this key before, which decides between
    /// `add_image` and `update_image`.
    is_new: bool,
}

/// Compositor image keys for natively painted SVG.
///
/// Held by the `LayoutThread` rather than by `ImageResolver`, which is rebuilt
/// every reflow: the whole point is to reuse a key across reflows instead of
/// re-uploading unchanged pixels.
#[derive(Default)]
pub(crate) struct NativeSVGImages {
    registrations: Mutex<HashMap<OpaqueNode, Registration>>,
}

impl NativeSVGImages {
    /// Renders `tree` if it changed and returns the key the display list
    /// should reference, queueing any upload onto `pending`.
    ///
    /// Returns `None` for a zero-sized box, and when the image cache cannot
    /// supply a key — in which case the caller paints nothing rather than
    /// showing a stale image at the wrong size.
    pub(crate) fn image_key_for(
        &self,
        node: OpaqueNode,
        image_cache: &dyn ImageCache,
        pending: &Mutex<Vec<PendingSVGPaint>>,
        tree: &SVGTree,
        size: DeviceIntSize,
        base: Affine,
    ) -> Option<ImageKey> {
        let width = u16::try_from(size.width).ok().filter(|width| *width > 0)?;
        let height = u16::try_from(size.height).ok().filter(|height| *height > 0)?;
        let hash = content_hash(tree);

        // Nothing changed: reuse the key and skip both the render and the
        // upload. This is the common case on any reflow that did not touch
        // this SVG.
        let existing = self.registrations.lock().get(&node).copied();
        if let Some(registration) = existing &&
            registration.size == (width, height) &&
            registration.hash == hash
        {
            return Some(registration.key);
        }

        // Render outside the lock: this is the expensive part, and holding a
        // registry-wide mutex across it would serialize SVG painting across
        // all layout threads. A given node is laid out at most once per pass,
        // so two threads cannot be here for the same node at the same time.
        let key = match existing {
            Some(registration) => registration.key,
            None => image_cache.get_image_key()?,
        };
        let pixmap = render::render(tree, width, height, base);

        self.registrations.lock().insert(
            node,
            Registration {
                key,
                size: (width, height),
                hash,
            },
        );
        pending.lock().push(PendingSVGPaint {
            key,
            descriptor: descriptor(width, height),
            data: SerializableImageData::Raw(GenericSharedMemory::from_vec(
                pixmap.data_as_u8_slice().to_vec(),
            )),
            is_new: existing.is_none(),
        });
        Some(key)
    }

    /// Hands queued uploads to the compositor. Must run on the layout thread,
    /// which is the only place `CrossProcessPaintApi` can be touched, and
    /// before the display list is sent so the images exist when it is drawn.
    pub(crate) fn flush(paint_api: &CrossProcessPaintApi, pending: Vec<PendingSVGPaint>) {
        for paint in pending {
            if paint.is_new {
                paint_api.add_image(paint.key, paint.descriptor, paint.data, false);
            } else {
                paint_api.update_image(paint.key, paint.descriptor, paint.data, None);
            }
        }
    }

    /// Releases every key back to the compositor. Called when the layout
    /// thread goes away; without it each pipeline leaks one key per SVG.
    pub(crate) fn release_all(&self, paint_api: &CrossProcessPaintApi) {
        for registration in self.registrations.lock().drain() {
            paint_api.delete_image(registration.1.key);
        }
    }
}

fn descriptor(width: u16, height: u16) -> ImageDescriptor {
    ImageDescriptor::new(
        width as i32,
        height as i32,
        ImageFormat::RGBA8,
        // Never opaque: an SVG only covers the pixels its shapes cover, and
        // claiming otherwise would let WebRender skip blending and paint the
        // uncovered pixels black. vello_cpu's `Pixmap` is premultiplied
        // RGBA8, which is exactly what `ImageFormat::RGBA8` means here, so the
        // bytes go across untouched.
        ImageDescriptorFlags::empty(),
    )
}
