use anyhow::{Context as _, Result, bail};
use objc2_core_graphics::{
    CGDisplayCopyAllDisplayModes, CGDisplayCopyDisplayMode, CGDisplayMode, CGDisplaySetDisplayMode,
    CGMainDisplayID,
};

/// Switches the main display to the largest 1x mode that fits in `width` by `height`, or the
/// smallest one when none fits. Returns whether the mode changed.
pub fn fit(width: u32, height: u32) -> Result<bool> {
    let main = CGMainDisplayID();
    let size = |m: &CGDisplayMode| {
        (
            CGDisplayMode::pixel_width(Some(m)),
            CGDisplayMode::pixel_height(Some(m)),
        )
    };
    let current = CGDisplayCopyDisplayMode(main).context("reading the display mode")?;
    let modes = unsafe { CGDisplayCopyAllDisplayModes(main, None) }.context("listing modes")?;
    let modes = unsafe { modes.cast_unchecked::<CGDisplayMode>() };
    let usable: Vec<_> = modes
        .iter()
        .filter(|m| {
            CGDisplayMode::is_usable_for_desktop_gui(Some(m))
                && CGDisplayMode::width(Some(m)) == size(m).0
        })
        .collect();
    let fits = |m: &CGDisplayMode| size(m).0 <= width as usize && size(m).1 <= height as usize;
    let area = |m: &CGDisplayMode| size(m).0 * size(m).1;
    let best = usable
        .iter()
        .filter(|m| fits(m))
        .max_by_key(|m| area(m))
        .or_else(|| usable.iter().min_by_key(|m| area(m)))
        .context("the display has no usable mode")?;

    if size(best) == size(&current) {
        return Ok(false);
    }

    let status = unsafe { CGDisplaySetDisplayMode(main, Some(best), None) };

    if status.0 != 0 {
        bail!("switching to {:?}: CGError {}", size(best), status.0);
    }

    Ok(true)
}
