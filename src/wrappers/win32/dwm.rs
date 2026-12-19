use windows_sys::Win32::Graphics::Dwm::DwmFlush;

/// The outcome of waiting for a desktop composition.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum CompositionWait {
    /// The call returned after the desktop window manager presented a composition.
    Composed,
    /// Composition is unavailable, such as in some remote sessions.
    Unavailable,
}

/// Blocks the calling thread until the next desktop composition.
pub fn wait_for_composition() -> CompositionWait {
    // SAFETY: DwmFlush has no arguments and only blocks the calling thread.
    if unsafe { DwmFlush() } >= 0 {
        CompositionWait::Composed
    } else {
        CompositionWait::Unavailable
    }
}
