// ROOMLER PATCH (FR-135 R12): the stream's one-frame slot, with a wake. On
// every OS, so its tests run on every CI lane; only quartz uses it.
mod slot;
pub use self::slot::FrameSlot;

cfg_if! {
    if #[cfg(quartz)] {
        mod quartz;
        pub use self::quartz::*;
    } else if #[cfg(x11)] {
        mod x11;
        pub use self::x11::*;
    } else if #[cfg(dxgi)] {
        mod dxgi;
        pub use self::dxgi::*;
    } else {
        //TODO: Fallback implementation.
    }
}
