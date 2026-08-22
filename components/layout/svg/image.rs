/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Getting painted SVG pixels to the compositor.
//!
//! The rasterization path never needed this: it hands a `data:` URL to the
//! image cache, which rasterizes with resvg and registers the result. The
//! native path paints in layout, so layout has to own the `ImageKey` — the
//! same thing canvas, WebGL and WebGPU already do through `CrossProcessPaintApi`.
//!
//! Keys are cached per node and reused. A key is only re-uploaded when the
//! scene's content hash or its device size changes, so a reflow that does not
//! touch an SVG costs nothing, and an animating one costs exactly one upload
//! per changed frame.
//!
//! # Not wired up yet, and why
//!
//! This cannot be reached from `LayoutContext`. `CrossProcessPaintApi` holds
//! `Cell`s and so is `!Sync`, while `LayoutContext` must be `Sync` because
//! layout runs in parallel — putting one inside the other fails to compile
//! with `Cell<u32> cannot be shared between threads safely` at every
//! parallel-layout call site. So an image key cannot be minted or uploaded
//! from the code that builds fragments, which is where the used size (and
//! therefore the pixmap size) is first known.
//!
//! Rendering itself is fine in parallel: `render` is pure and touches nothing
//! shared. Only the registration has to happen on the layout thread. Three
//! ways out, in increasing order of cost:
//!
//! 1. Render during fragment construction, queue `(node, pixmap)` on a
//!    `Mutex<Vec<_>>` in `ImageResolver`, and drain it on the layout thread
//!    between tree building and display-list construction — the point where
//!    `LayoutThread` still owns `paint_api` and the key is still needed. This
//!    is the same shape as the existing `pending_rasterization_images` queue,
//!    so it follows precedent rather than inventing a mechanism. The fragment
//!    has to reference the node rather than carry the key, so the display-list
//!    builder can look the key up after the drain.
//! 2. Carry the `SVGTree` on the fragment and render *and* register during
//!    display-list construction, which is serial and on the layout thread.
//!    Simplest control flow, but it needs a new `Fragment` variant, and every
//!    exhaustive match over `Fragment` then has to grow an arm.
//! 3. Make `CrossProcessPaintApi` `Sync`. Smallest call-site change and the
//!    largest blast radius; an upstream decision, not one to take here.
//!
//! Option 1 is the recommendation. It is left undone deliberately: it is a
//! design choice with consequences for the fragment tree, and there is no way
//! to validate the resulting frame timing without measuring it.

use std::collections::HashMap;
use std::collections::hash_map::Entry as MapEntry;

use kurbo::Affine;

use paint_api::{CrossProcessPaintApi, SerializableImageData};
use parking_lot::Mutex;
use servo_base::generic_channel::GenericSharedMemory;
use servo_base::id::WebViewId;
use style::dom::OpaqueNode;
use webrender_api::units::DeviceIntSize;
use webrender_api::{
    ImageDescriptor, ImageDescriptorFlags, ImageFormat, ImageKey,
};

use super::render;
use super::scene::{SVGTree, content_hash};

/// What was registered for a node last time.
struct Registration {
    key: ImageKey,
    size: (u16, u16),
    hash: u64,
}

/// Owns the compositor image keys for natively painted SVG.
pub(crate) struct NativeSVGImages {
    paint_api: CrossProcessPaintApi,
    webview_id: WebViewId,
    registrations: Mutex<HashMap<OpaqueNode, Registration>>,
}

impl NativeSVGImages {
    pub(crate) fn new(paint_api: CrossProcessPaintApi, webview_id: WebViewId) -> Self {
        Self {
            paint_api,
            webview_id,
            registrations: Mutex::new(HashMap::new()),
        }
    }

    /// Renders `tree` at `size` device pixels and returns a key the display
    /// list can reference, reusing the previous upload when nothing changed.
    ///
    /// `base` is the user-space-to-device transform: the viewport's
    /// `viewBox` mapping composed with the device pixel ratio.
    ///
    /// Returns `None` for a zero-sized box, and if the compositor declines to
    /// mint a key — in which case the caller paints nothing rather than
    /// falling back to a stale image at the wrong size.
    pub(crate) fn image_key_for(
        &self,
        node: OpaqueNode,
        tree: &SVGTree,
        size: DeviceIntSize,
        base: Affine,
    ) -> Option<ImageKey> {
        let width = u16::try_from(size.width).ok().filter(|width| *width > 0)?;
        let height = u16::try_from(size.height).ok().filter(|height| *height > 0)?;
        let hash = content_hash(tree);

        let mut registrations = self.registrations.lock();
        match registrations.entry(node) {
            MapEntry::Occupied(mut occupied) => {
                let registration = occupied.get_mut();
                if registration.size == (width, height) && registration.hash == hash {
                    return Some(registration.key);
                }
                let pixmap = render::render(tree, width, height, base);
                self.paint_api.update_image(
                    registration.key,
                    descriptor(width, height),
                    image_data(&pixmap),
                    None,
                );
                registration.size = (width, height);
                registration.hash = hash;
                Some(registration.key)
            },
            MapEntry::Vacant(vacant) => {
                let key = self.paint_api.generate_image_key_blocking(self.webview_id)?;
                let pixmap = render::render(tree, width, height, base);
                self.paint_api.add_image(
                    key,
                    descriptor(width, height),
                    image_data(&pixmap),
                    false,
                );
                vacant.insert(Registration {
                    key,
                    size: (width, height),
                    hash,
                });
                Some(key)
            },
        }
    }
}

impl Drop for NativeSVGImages {
    fn drop(&mut self) {
        // The keys outlive this layout pass in the compositor, so they have
        // to be handed back explicitly or every reflow leaks one per SVG.
        for registration in self.registrations.lock().values() {
            self.paint_api.delete_image(registration.key);
        }
    }
}

fn descriptor(width: u16, height: u16) -> ImageDescriptor {
    ImageDescriptor::new(
        width as i32,
        height as i32,
        ImageFormat::RGBA8,
        // Never opaque: an SVG only covers the pixels its shapes cover, and
        // marking it opaque would let WebRender skip blending and paint the
        // uncovered pixels as black.
        ImageDescriptorFlags::empty(),
    )
}

/// vello_cpu's `Pixmap` is premultiplied RGBA8, which is exactly WebRender's
/// `ImageFormat::RGBA8`, so the bytes go across untouched.
fn image_data(pixmap: &vello_cpu::Pixmap) -> SerializableImageData {
    SerializableImageData::Raw(GenericSharedMemory::from_vec(
        pixmap.data_as_u8_slice().to_vec(),
    ))
}
