use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

use loophole_wire::FromAgent;
use objc2_app_kit::NSCursor;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGBitmapContextCreate, CGColorSpace, CGContext};

// One frame at 60 Hz. macOS has no cursor change notification for other apps' cursors.
const POLL: Duration = Duration::from_millis(16);

/// kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little, BGRA in memory.
const BGRA_PREMULTIPLIED: u32 = 2 | (2 << 12);

pub struct Watch(Arc<AtomicBool>);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[derive(PartialEq, Eq)]
struct Shape {
    width: u32,
    height: u32,
    hot_x: u32,
    hot_y: u32,
    data: Vec<u8>,
}

#[expect(
    deprecated,
    reason = "ScreenCaptureKit only draws the cursor into the picture, which would put it behind the video's latency"
)]
fn current(scale: f64) -> Option<Shape> {
    let cursor = NSCursor::currentSystemCursor()?;
    let image = cursor.image();
    let size = image.size();
    let hot = cursor.hotSpot();
    let (width, height) = (
        (size.width * scale).ceil() as usize,
        (size.height * scale).ceil() as usize,
    );

    if width == 0 || height == 0 || width > 512 || height > 512 {
        return None;
    }

    let cg = unsafe { image.CGImageForProposedRect_context_hints(ptr::null_mut(), None, None) }?;
    let mut data = vec![0_u8; width * height * 4];
    let space = CGColorSpace::new_device_rgb()?;
    let context = unsafe {
        CGBitmapContextCreate(
            data.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            BGRA_PREMULTIPLIED,
        )
    }?;
    let rect = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(width as f64, height as f64),
    );
    CGContext::draw_image(Some(&context), rect, Some(&cg));
    drop(context);

    // CGBitmapContext has no straight-alpha RGBA format.
    for px in data.as_chunks_mut::<4>().0 {
        let a = u16::from(px[3]);

        if a != 0 && a != 255 {
            for c in &mut px[..3] {
                *c = (u16::from(*c) * 255 / a).min(255) as u8;
            }
        }
    }

    Some(Shape {
        width: width as u32,
        height: height as u32,
        hot_x: (hot.x * scale).round() as u32,
        hot_y: (hot.y * scale).round() as u32,
        data,
    })
}

/// Sends the cursor's image whenever it changes, until the watch is dropped. `scale` is video
/// pixels per point.
pub fn watch(tx: Sender<FromAgent>, scale: f64) -> Watch {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);

    thread::spawn(move || {
        let mut last = None;

        while !stopped.load(Ordering::Relaxed) {
            if let Some(shape) = current(scale)
                && last.as_ref() != Some(&shape)
            {
                let message = FromAgent::Cursor {
                    width: shape.width,
                    height: shape.height,
                    hot_x: shape.hot_x,
                    hot_y: shape.hot_y,
                    data: shape.data.clone(),
                };

                if tx.send(message).is_err() {
                    return;
                }

                last = Some(shape);
            }

            thread::sleep(POLL);
        }
    });

    Watch(stop)
}
