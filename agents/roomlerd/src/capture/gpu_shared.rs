// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! FR-167 R5 (FR-135 §6.3) — two D3D11 devices on one adapter, and the
//! keyed-mutex surfaces a frame crosses from one to the other.
//!
//! ## Why two devices
//!
//! Today the capture's device is the encoder's. The DXGI arm copies each
//! duplicated frame into a pool texture on its own device, and a QSV encoder's
//! pool is derived from that same device (`encode::ffmpeg::gpu_input`). A
//! capture rebuild (a lock edge, a desktop switch, `ACCESS_LOST`) makes a new
//! device, and the encoder reopens on it (`encoder::follow_capture_device`),
//! which BLOCKS for 0.6–0.9 s on Iris Xe. With two devices the capture writes
//! on its device A and the encoder reads on its device B, made by A's adapter
//! LUID ([`device_on_luid`]), so a rebuild of A on the same adapter leaves B,
//! and the encoder, where they are.
//!
//! ## The hand-off
//!
//! A slot is one BGRA texture made on A with `SHARED_KEYEDMUTEX |
//! SHARED_NTHANDLE` and opened on B through its NT handle, once, when the slots
//! are made ([`SharedSlots::new`]): S13 found the cost of an open at a first
//! frame. Its keyed mutex orders the two devices' work with no CPU wait for
//! the GPU:
//!
//! | Side | Acquires with | Then | Releases with |
//! |---|---|---|---|
//! | A ([`SharedSlots::fill_on_a`]) | the slot's key: 0 when fresh or taken by B, 1 when B never took its last frame | writes the frame | 1, then flushes A's context so B's acquire sees the write |
//! | B ([`SharedSlots::hold_on_b`]) | 1 | encodes | 0, when its [`HeldOnB`] is dropped |
//!
//! ⚠️ `AcquireSync` answers `WAIT_TIMEOUT` (0x102) and `WAIT_ABANDONED`
//! (0x80), two SUCCESS codes the windows crate's `Result` turns into `Ok`.
//! They are read raw here ([`acquire_sync`], [`classify`]): only `S_OK` holds
//! the mutex, and anything else is a frame not handed over. An abandoned slot
//! is retired: its contents and its mutex are undefined.
//!
//! ## The mark
//!
//! B carries a mark in its private data ([`mark_shared`]). An encoder that opens
//! its GPU input on a marked device also needs its cell's `gpu-shared` proof
//! (`gpu_input::plan`), which only the probe's `gpu-shared` child gives
//! (`encode::caps::shared`): a form no child has opened never opens in the
//! daemon (`encoder-cells` §1).

// The probe's `gpu-shared` child, the one caller of the hand-off, opens an
// encoder, so it is built with `ffmpeg-encoder` only.
#![cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::{CloseHandle, LUID};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11Device1, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter1,
    IDXGIDevice, IDXGIFactory4, IDXGIKeyedMutex, IDXGIResource1,
};
use windows::core::{Interface, PCWSTR};

/// The shared mark's key in a D3D11 device's private data: a GUID of our own.
const SHARED_MARK: windows::core::GUID =
    windows::core::GUID::from_u128(0x4f2b_93a7_6d1e_4c85_b0f3_2a9e_71c4_d856);

/// What the mark holds. Its presence is the mark; the bytes only name it.
const SHARED_MARK_VALUE: &[u8] = b"gpu-shared";

/// Whether this process has marked a device ([`mark_shared`]). Until then
/// [`shared_mark`] reads nothing, so a process with no two-device pair makes
/// no call it did not make before.
static SHARED_ANY: AtomicBool = AtomicBool::new(false);

/// How long one side waits for a slot's mutex in the probe child: far longer
/// than a hand-off takes (S13 measured well under a millisecond on neo16), and
/// short enough that a slot nobody will release costs the cell, not the child's
/// whole bound.
pub(crate) const PROBE_SYNC_MS: u32 = 500;

/// Mark `device` as an encode-side device B: its frames come across the
/// two-device hand-off. The mark lives and dies with the device.
pub(crate) fn mark_shared(device: &ID3D11Device) -> Result<()> {
    SHARED_ANY.store(true, Ordering::Release);
    let size = u32::try_from(SHARED_MARK_VALUE.len()).map_err(|_| anyhow!("a mark too long"))?;
    // SAFETY: `size` bytes at a static, which D3D11 copies before it returns.
    unsafe { device.SetPrivateData(&SHARED_MARK, size, Some(SHARED_MARK_VALUE.as_ptr().cast())) }
        .map_err(|e| anyhow!("SetPrivateData: {e}"))
}

/// Whether `device` carries the shared mark ([`mark_shared`]). A process that
/// never marked one reads no private data at all.
pub(crate) fn shared_mark(device: &ID3D11Device) -> bool {
    shared_mark_with(&SHARED_ANY, device)
}

fn shared_mark_with(any: &AtomicBool, device: &ID3D11Device) -> bool {
    if !any.load(Ordering::Acquire) {
        return false;
    }
    let mut size = 0u32;
    // SAFETY: a size query: no buffer, a valid out-param. An unmarked device
    // answers DXGI_ERROR_NOT_FOUND.
    unsafe { device.GetPrivateData(&SHARED_MARK, &mut size, None) }.is_ok() && size > 0
}

/// Why a side did not get a slot's mutex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncError {
    /// `WAIT_TIMEOUT`: the other side holds the slot, or nobody released it
    /// with the key asked for.
    Timeout,
    /// `WAIT_ABANDONED`: a device that held it went away holding it. The slot
    /// is retired.
    Abandoned,
    /// Any other answer: a failure (a removed device, a bad call).
    Failed(i32),
    /// The slot was retired by an earlier abandon, and is not asked again.
    Retired,
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncError::Timeout => f.write_str("timeout"),
            SyncError::Abandoned => f.write_str("abandoned"),
            SyncError::Failed(hr) => write!(f, "hr=0x{:08X}", *hr as u32),
            SyncError::Retired => f.write_str("retired"),
        }
    }
}

impl std::error::Error for SyncError {}

/// What an `AcquireSync` answer means. Only `S_OK` holds the mutex: the two
/// wait codes are successes to the windows crate, and `S_FALSE` or any other
/// positive code is no hold either.
pub(crate) const fn classify(hr: i32) -> Result<(), SyncError> {
    match hr {
        0 => Ok(()),
        0x102 => Err(SyncError::Timeout),
        0x80 => Err(SyncError::Abandoned),
        other => Err(SyncError::Failed(other)),
    }
}

/// `AcquireSync(key, ms)`, its answer read raw ([`classify`]).
pub(crate) fn acquire_sync(km: &IDXGIKeyedMutex, key: u64, ms: u32) -> Result<(), SyncError> {
    // SAFETY: the vtable call the windows crate's own wrapper makes, on a live
    // keyed mutex; only the mapping of its HRESULT differs.
    let hr = unsafe { (Interface::vtable(km).AcquireSync)(Interface::as_raw(km), key, ms) };
    classify(hr.0)
}

/// The LUID of the adapter `device` lives on.
pub(crate) fn luid_of(device: &ID3D11Device) -> Result<LUID> {
    let dxgi: IDXGIDevice = device
        .cast()
        .map_err(|e| anyhow!("IDXGIDevice is not available: {e}"))?;
    // SAFETY: plain COM calls on a live device and the adapter it returns.
    let desc = unsafe { dxgi.GetAdapter().and_then(|adapter| adapter.GetDesc()) }
        .map_err(|e| anyhow!("the device's adapter: {e}"))?;
    Ok(desc.AdapterLuid)
}

/// A device on the adapter with `luid`, made as the DXGI arm makes its own
/// (`dxgi_direct::create_device_on`: BGRA and video support, BGRA alone where
/// video is refused), so the encoder's device B is the device A would be.
pub(crate) fn device_on_luid(luid: LUID) -> Result<ID3D11Device> {
    // SAFETY: a DXGI factory, the adapter it finds by LUID, a device on it.
    unsafe {
        let factory: IDXGIFactory4 =
            CreateDXGIFactory1().map_err(|e| anyhow!("CreateDXGIFactory1: {e}"))?;
        let adapter: IDXGIAdapter1 = factory
            .EnumAdapterByLuid(luid)
            .map_err(|e| anyhow!("EnumAdapterByLuid: {e}"))?;
        crate::system_context::dxgi_direct::create_device_on(&adapter)
            .map(|(device, _context)| device)
            .map_err(|e| anyhow!("D3D11CreateDevice on that adapter: {e}"))
    }
}

/// Turn `device`'s multithread protection on, or refuse it: the slots are
/// written on A's capture thread and read on B's encode thread, while other
/// threads use the same immediate contexts (`gpu_frame::TexturePool::new`).
fn protect(device: &ID3D11Device) -> Result<()> {
    // SAFETY: plain COM calls on a live device; the immediate context is a new
    // reference, and the cast is a QueryInterface.
    unsafe {
        let context = device
            .GetImmediateContext()
            .map_err(|e| anyhow!("GetImmediateContext: {e}"))?;
        let multithread: ID3D11Multithread = context
            .cast()
            .map_err(|e| anyhow!("ID3D11Multithread is not available: {e}"))?;
        let _ = multithread.SetMultithreadProtected(true);
        if !multithread.GetMultithreadProtected().as_bool() {
            return Err(anyhow!("the device refused multithread protection"));
        }
    }
    Ok(())
}

/// One surface of the pool: made on A, opened on B.
struct Slot {
    on_a: ID3D11Texture2D,
    km_a: IDXGIKeyedMutex,
    on_b: ID3D11Texture2D,
    km_b: IDXGIKeyedMutex,
    /// The key A acquires with next: 0 while the slot is fresh or B took its
    /// frame, 1 while it holds a frame B never took (a newer one replaced it).
    next_a: u64,
    /// An acquire answered `WAIT_ABANDONED`: never used again.
    retired: bool,
}

impl Slot {
    fn acquire(&mut self, on_b: bool, ms: u32) -> Result<(), SyncError> {
        if self.retired {
            return Err(SyncError::Retired);
        }
        let (km, key) = if on_b {
            (&self.km_b, 1)
        } else {
            (&self.km_a, self.next_a)
        };
        let got = acquire_sync(km, key, ms);
        if got == Err(SyncError::Abandoned) {
            self.retired = true;
        }
        got
    }
}

/// The slots a frame crosses from device A to device B ([module docs](self)).
pub(crate) struct SharedSlots {
    a: ID3D11Device,
    b: ID3D11Device,
    width: u32,
    height: u32,
    slots: Vec<Slot>,
}

impl SharedSlots {
    /// `count` slots of `width × height` BGRA, made on `a` and opened on `b`
    /// now, never at a first frame. Turns both devices' multithread protection
    /// on, refusing a device that will not take it, and marks `b`
    /// ([`mark_shared`]).
    pub(crate) fn new(
        a: &ID3D11Device,
        b: &ID3D11Device,
        count: usize,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        protect(a).context("device A")?;
        protect(b).context("device B")?;
        let b1: ID3D11Device1 = b
            .cast()
            .map_err(|e| anyhow!("ID3D11Device1 is not available on device B: {e}"))?;
        let slots = (0..count)
            .map(|i| make_slot(a, &b1, width, height).with_context(|| format!("slot {i}")))
            .collect::<Result<Vec<_>>>()?;
        mark_shared(b).context("marking device B")?;
        Ok(Self {
            a: a.clone(),
            b: b.clone(),
            width,
            height,
            slots,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    pub(crate) fn device_b(&self) -> &ID3D11Device {
        &self.b
    }

    pub(crate) fn dims(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// A's side of slot `i`: acquire it with its key, let `write` fill its
    /// texture through A's immediate context, release it with 1 and flush, so
    /// B's acquire sees the write. A `write` that fails still releases the
    /// slot, to the key it was acquired with: B never takes a half-written
    /// frame.
    pub(crate) fn fill_on_a(
        &mut self,
        i: usize,
        ms: u32,
        write: impl FnOnce(&ID3D11DeviceContext, &ID3D11Texture2D) -> Result<()>,
    ) -> Result<()> {
        let slot = self
            .slots
            .get_mut(i)
            .ok_or_else(|| anyhow!("no slot {i}"))?;
        let key = slot.next_a;
        slot.acquire(false, ms)
            .with_context(|| format!("A's AcquireSync({key}) on slot {i}"))?;
        // SAFETY: a new reference to A's immediate context; the slot's texture
        // lives on A, and A holds its mutex from here to the release.
        let context = unsafe { self.a.GetImmediateContext() }
            .map_err(|e| anyhow!("GetImmediateContext on A: {e}"));
        let written = context.and_then(|context| {
            write(&context, &slot.on_a)?;
            Ok(context)
        });
        match written {
            Ok(context) => {
                // SAFETY: A holds the mutex with `key`; releasing with 1 hands
                // the slot to B's acquire, and the flush submits the release.
                unsafe {
                    slot.km_a
                        .ReleaseSync(1)
                        .map_err(|e| anyhow!("A's ReleaseSync(1) on slot {i}: {e}"))?;
                    context.Flush();
                }
                slot.next_a = 1;
                Ok(())
            }
            Err(e) => {
                // SAFETY: A holds the mutex with `key`, and gives it back.
                let _ = unsafe { slot.km_a.ReleaseSync(key) };
                Err(e.context(format!("writing slot {i} on A")))
            }
        }
    }

    /// B's side of slot `i`: acquire it with 1, the key A released it with.
    /// B holds it until the [`HeldOnB`] is dropped, which releases it with 0.
    pub(crate) fn hold_on_b(&mut self, i: usize, ms: u32) -> Result<HeldOnB<'_>, SyncError> {
        let (width, height) = (self.width, self.height);
        let b = &self.b;
        let Some(slot) = self.slots.get_mut(i) else {
            return Err(SyncError::Failed(
                windows::Win32::Foundation::E_INVALIDARG.0,
            ));
        };
        slot.acquire(true, ms)?;
        Ok(HeldOnB {
            slot,
            b,
            width,
            height,
        })
    }
}

/// Slot `i` held by device B: the texture a B-side encoder reads. Dropping it
/// releases the slot with 0, so A's next acquire of it uses 0.
pub(crate) struct HeldOnB<'a> {
    slot: &'a mut Slot,
    b: &'a ID3D11Device,
    width: u32,
    height: u32,
}

impl HeldOnB<'_> {
    /// The slot's texture on B.
    pub(crate) fn texture(&self) -> &ID3D11Texture2D {
        &self.slot.on_b
    }

    pub(crate) fn device(&self) -> &ID3D11Device {
        self.b
    }

    pub(crate) fn dims(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

impl Drop for HeldOnB<'_> {
    fn drop(&mut self) {
        // SAFETY: B holds the mutex with 1 since `hold_on_b`; the release is
        // queued after every B-side command already submitted, an encoder's
        // read of the texture included.
        let _ = unsafe { self.slot.km_b.ReleaseSync(0) };
        self.slot.next_a = 0;
    }
}

/// One slot: the texture on A, its NT handle, the texture on B, the handle
/// closed again (each texture holds the resource).
fn make_slot(a: &ID3D11Device, b1: &ID3D11Device1, width: u32, height: u32) -> Result<Slot> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        // A copy destination on A (or a VideoProcessor output), and a
        // VideoProcessor input on B, as S13's bench made them.
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
            as u32,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: a fully initialised desc, no initial data, a valid out-param.
    unsafe { a.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .map_err(|e| anyhow!("CreateTexture2D({width}x{height}, keyed mutex): {e}"))?;
    let on_a = texture.ok_or_else(|| anyhow!("CreateTexture2D returned no texture"))?;
    let km_a: IDXGIKeyedMutex = on_a
        .cast()
        .map_err(|e| anyhow!("the texture on A has no keyed mutex: {e}"))?;
    let resource: IDXGIResource1 = on_a
        .cast()
        .map_err(|e| anyhow!("IDXGIResource1 is not available: {e}"))?;
    // SAFETY: read and write access, no name, default security, on the
    // texture just made.
    let handle = unsafe {
        resource.CreateSharedHandle(
            None,
            DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
            PCWSTR::null(),
        )
    }
    .map_err(|e| anyhow!("CreateSharedHandle: {e}"))?;
    // SAFETY: an NT handle this process made just now; closed after the open,
    // whatever its answer.
    let opened: windows::core::Result<ID3D11Texture2D> = unsafe { b1.OpenSharedResource1(handle) };
    // SAFETY: the handle is ours and used no more.
    let _ = unsafe { CloseHandle(handle) };
    let on_b = opened.map_err(|e| anyhow!("OpenSharedResource1 on B: {e}"))?;
    let km_b: IDXGIKeyedMutex = on_b
        .cast()
        .map_err(|e| anyhow!("the texture on B has no keyed mutex: {e}"))?;
    Ok(Slot {
        on_a,
        km_a,
        on_b,
        km_b,
        next_a: 0,
        retired: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    };

    /// WARP: the software rasterizer every Windows has, so the test needs no GPU.
    fn warp() -> ID3D11Device {
        let mut device: Option<ID3D11Device> = None;
        // SAFETY: valid out-params; WARP needs no adapter.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        }
        .expect("a WARP device");
        device.expect("a WARP device")
    }

    /// A pattern no two pixels share in one row: B = x, G = y, R = x ^ y,
    /// shifted by `seed` so two frames differ.
    fn pattern(width: u32, height: u32, seed: u8) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(width as usize * 4 * height as usize);
        for y in 0..height {
            for x in 0..width {
                let (x, y) = (x as u8, y as u8);
                bytes.extend_from_slice(&[x.wrapping_add(seed), y, x ^ y, 0xff]);
            }
        }
        bytes
    }

    fn write(
        width: u32,
        bytes: &[u8],
    ) -> impl FnOnce(&ID3D11DeviceContext, &ID3D11Texture2D) -> Result<()> + '_ {
        move |context, texture| {
            // SAFETY: `bytes` holds the texture's rows of `width × 4` bytes.
            unsafe {
                context.UpdateSubresource(texture, 0, None, bytes.as_ptr().cast(), width * 4, 0)
            };
            Ok(())
        }
    }

    /// The pair the tests run on: A on WARP, B made by A's adapter LUID.
    fn pair() -> (ID3D11Device, ID3D11Device) {
        let a = warp();
        let b = device_on_luid(luid_of(&a).expect("A's LUID")).expect("B on A's adapter");
        (a, b)
    }

    /// Only `S_OK` holds the mutex: the two wait codes, which the windows
    /// crate reads as `Ok`, and `S_FALSE` are no hold.
    #[test]
    fn only_s_ok_holds_a_keyed_mutex() {
        assert_eq!(classify(0), Ok(()));
        assert_eq!(classify(0x102), Err(SyncError::Timeout));
        assert_eq!(classify(0x80), Err(SyncError::Abandoned));
        assert_eq!(classify(1), Err(SyncError::Failed(1)), "S_FALSE");
        let e_fail = windows::Win32::Foundation::E_FAIL.0;
        assert_eq!(classify(e_fail), Err(SyncError::Failed(e_fail)));
        assert_eq!(SyncError::Failed(e_fail).to_string(), "hr=0x80004005");
    }

    /// Device B is made by A's adapter LUID: the same adapter, another device.
    #[test]
    fn device_b_is_another_device_on_a_s_adapter() {
        let (a, b) = pair();
        let (la, lb) = (luid_of(&a).unwrap(), luid_of(&b).unwrap());
        assert_eq!((la.LowPart, la.HighPart), (lb.LowPart, lb.HighPart));
        assert_ne!(a.as_raw(), b.as_raw(), "a device of its own");
    }

    /// A process that never marked a device reads no mark, not even off a
    /// device that carries one. Once it has, a marked device reads it, and
    /// any other does not.
    #[test]
    fn the_shared_mark_is_read_only_once_this_process_marked_a_device() {
        let device = warp();
        let up = AtomicBool::new(true);
        assert!(!shared_mark_with(&up, &device), "unmarked");
        mark_shared(&device).expect("SetPrivateData on WARP");
        let down = AtomicBool::new(false);
        assert!(
            !shared_mark_with(&down, &device),
            "the flag down: nothing is read"
        );
        assert!(shared_mark_with(&up, &device));
        assert!(shared_mark(&device));
        assert!(!shared_mark(&warp()), "another device carries none");
    }

    /// The hand-off, end to end: what A writes into a slot, B reads out of it,
    /// and only B is marked. A frame B never took is taken again by A with 1;
    /// one B took, with 0.
    #[test]
    fn a_frame_written_on_a_is_read_on_b() {
        let (a, b) = pair();
        let (w, h) = (37, 21);
        let mut slots = SharedSlots::new(&a, &b, 2, w, h).expect("keyed-mutex slots on WARP");
        assert_eq!(slots.len(), 2);
        assert!(shared_mark(&b), "B is marked");
        assert!(!shared_mark(&a), "A is not");
        for (round, seed) in [(0u8, 0u8), (1, 7)] {
            let expected = pattern(w, h, seed);
            slots
                .fill_on_a(0, PROBE_SYNC_MS, write(w, &expected))
                .unwrap_or_else(|e| panic!("round {round}: {e:#}"));
            let held = slots.hold_on_b(0, PROBE_SYNC_MS).expect("B takes slot 0");
            assert_eq!(held.dims(), (w, h));
            let read = crate::capture::gpu_frame::read_texture(held.device(), held.texture(), w, h)
                .expect("a readback on B");
            assert_eq!(read, expected, "round {round}: B reads what A wrote");
        }
        // A frame B never takes: A writes slot 1 twice, the second time with
        // the key it released the first with.
        let first = pattern(w, h, 1);
        slots.fill_on_a(1, PROBE_SYNC_MS, write(w, &first)).unwrap();
        let second = pattern(w, h, 2);
        slots
            .fill_on_a(1, PROBE_SYNC_MS, write(w, &second))
            .expect("a superseded slot is taken again with 1");
        let held = slots.hold_on_b(1, PROBE_SYNC_MS).unwrap();
        let read =
            crate::capture::gpu_frame::read_texture(held.device(), held.texture(), w, h).unwrap();
        assert_eq!(read, second, "B reads the newer frame");
    }

    /// B waits for nothing A has not released: a slot A never filled times
    /// out on B, and the timeout is an error, not the `Ok` the windows crate
    /// would have made of it. While B holds a slot, A cannot take it.
    #[test]
    fn neither_side_takes_a_slot_the_other_has_not_released() {
        let (a, b) = pair();
        let (w, h) = (8, 8);
        let mut slots = SharedSlots::new(&a, &b, 1, w, h).unwrap();
        assert_eq!(
            slots.hold_on_b(0, 20).err(),
            Some(SyncError::Timeout),
            "nothing written yet"
        );
        let bytes = pattern(w, h, 3);
        slots.fill_on_a(0, PROBE_SYNC_MS, write(w, &bytes)).unwrap();
        let held = slots.hold_on_b(0, PROBE_SYNC_MS).unwrap();
        drop(held);
        // B released with 0; A takes it with 0 and writes again.
        slots.fill_on_a(0, PROBE_SYNC_MS, write(w, &bytes)).unwrap();
        // Hold B's side across A's try: A asks with 1, the key it released
        // with, and must wait it out.
        let km_b = {
            let held = slots.hold_on_b(0, PROBE_SYNC_MS).unwrap();
            let km = held.slot.km_b.clone();
            std::mem::forget(held);
            km
        };
        assert_eq!(slots.slots[0].next_a, 1);
        let err = slots
            .fill_on_a(0, 20, write(w, &bytes))
            .expect_err("B holds the slot");
        assert_eq!(
            err.downcast_ref::<SyncError>(),
            Some(&SyncError::Timeout),
            "{err:#}"
        );
        // SAFETY: B holds it with 1 since the forgotten guard; release it.
        unsafe { km_b.ReleaseSync(0) }.unwrap();
    }

    /// A write that fails gives the slot back with the key it was taken with:
    /// B never takes a half-written frame, and A can take it again.
    #[test]
    fn a_failed_write_hands_nothing_to_b() {
        let (a, b) = pair();
        let mut slots = SharedSlots::new(&a, &b, 1, 8, 8).unwrap();
        let err = slots
            .fill_on_a(0, PROBE_SYNC_MS, |_, _| {
                Err(anyhow!("a planted write failure"))
            })
            .expect_err("the write failed");
        assert!(format!("{err:#}").contains("a planted write failure"));
        assert_eq!(slots.hold_on_b(0, 20).err(), Some(SyncError::Timeout));
        let bytes = pattern(8, 8, 4);
        slots
            .fill_on_a(0, PROBE_SYNC_MS, write(8, &bytes))
            .expect("A takes it again with 0");
    }
}
