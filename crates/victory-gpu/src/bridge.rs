//! The unified memory bridge: textures the title fills, made in the PC's
//! memory when the card's own is full.
//!
//! The console has one pool of memory that its processor and its graphics
//! share, and the title streams its textures into it as if the card could
//! read anything there. A PC card has memory of its own. On an 8 GB card the
//! world's textures do not fit in it, and so far a texture made past the
//! card's line ([`crate::resource::room`]) waited, drawn grey or black, until
//! idle ones were let go. A texture that was let in all the same pushed the
//! card past its budget, and Windows then moved the card's memory into the
//! PC's and back on its own terms, which is the 2 to 5 frames a second of
//! docs/8gb-cards.md.
//!
//! With the bridge on (`VICTORY_UNIFIED=1`, `victory play --unified`) such a
//! texture is made in the PC's memory instead: a committed resource in a
//! custom heap of memory pool L0 that the processor cannot map
//! (`D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE`). The card reads it over PCIe, as
//! it reads the upload and shared buffers the layer has always kept there. It
//! is drawn at once, slower to sample than one on the card, and never moved
//! by Windows: the card keeps to its own budget and the PC holds the rest, as
//! the console's single pool did.
//!
//! What the bridge takes is bounded three ways: its own limit
//! (`VICTORY_UNIFIED_MB`; a quarter of the PC's memory, at most 24 GiB), what
//! DXGI's budget for the PC memory the card uses still leaves
//! (`VICTORY_UNIFIED_KEEP_MB` of it, 8 GiB, stays free), and the PC's own
//! memory: nothing is bridged while [`crate::residency::pressured`] says the
//! PC runs short. A texture refused by all of them waits for room, as before.
//!
//! The textures it made are not counted with the card's ([`made`]): the room
//! line and the sweep that lets idle textures go see the card alone. An
//! idle bridged texture is let go as any other, and made again where there
//! is room when it is next used, so textures move back to the card as it
//! frees up.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// Creations the driver refused before the bridge turns itself off.
const FAILURES_ALLOWED: u64 = 8;

/// Textures in the PC's memory now, and their bytes.
static HELD: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Textures made in the PC's memory since the start, and their bytes.
static MADE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Why a texture was not bridged, since the start: [`Refusal`] in order.
static REFUSED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Creations in the PC's memory that the driver refused.
static FAILED: AtomicU64 = AtomicU64::new(0);
/// Set when the driver refused too many ([`FAILURES_ALLOWED`]).
static BROKEN: AtomicBool = AtomicBool::new(false);

/// Whether the bridge is on: `VICTORY_UNIFIED=1`, and the driver has not
/// refused it.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    let on = *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_UNIFIED").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!(
                limit_mb = limit() / MIB,
                keep_mb = keep() / MIB,
                "unified memory bridge on: textures that do not fit on the card are made in the PC's memory \
                 (VICTORY_UNIFIED_MB: the most; VICTORY_UNIFIED_KEEP_MB: what stays free of the PC memory the card may use)"
            );
        }
        on
    });
    on && !BROKEN.load(Relaxed)
}

/// The most the bridge holds: `VICTORY_UNIFIED_MB`, else a quarter of the
/// PC's memory, at most 24 GiB (at least 1 GiB).
fn limit() -> u64 {
    static LIMIT: OnceLock<u64> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("VICTORY_UNIFIED_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|mb| mb * MIB)
            .unwrap_or_else(|| default_limit(crate::residency::total_physical()))
    })
}

fn default_limit(physical: u64) -> u64 {
    (physical / 4).clamp(GIB, 24 * GIB)
}

/// What stays free of DXGI's budget for the PC memory the card uses:
/// `VICTORY_UNIFIED_KEEP_MB`, else 8 GiB. The layer's upload and shared
/// buffers, the driver's own and the frame generator live there too.
fn keep() -> u64 {
    static KEEP: OnceLock<u64> = OnceLock::new();
    *KEEP.get_or_init(|| {
        std::env::var("VICTORY_UNIFIED_KEEP_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(8 * GIB, |mb| mb * MIB)
    })
}

/// Why the bridge did not take a texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Refusal {
    /// It holds its limit ([`limit`]).
    Limit,
    /// DXGI's budget for the PC memory the card uses has less than
    /// [`keep`] free after it.
    SharedBudget,
    /// The PC runs short of memory ([`crate::residency::pressured`]).
    HostPressure,
    /// The system did not say what the card and the PC have in use.
    NoMemory,
}

/// The bridge's decision with every input passed in, for tests: whether
/// `bytes` more may be made in the PC's memory with `held` there now.
/// `memory` is [`crate::host::Host::video_memory`]: the card's budget and
/// use, then the shared group's.
pub(crate) fn decide(
    memory: Option<[u64; 4]>,
    held: u64,
    bytes: u64,
    limit: u64,
    keep: u64,
    pressured: bool,
) -> Result<(), Refusal> {
    if pressured {
        return Err(Refusal::HostPressure);
    }
    if held.saturating_add(bytes) > limit {
        return Err(Refusal::Limit);
    }
    let Some([_, _, shared_budget, shared_used]) = memory else {
        return Err(Refusal::NoMemory);
    };
    if shared_used.saturating_add(bytes).saturating_add(keep) > shared_budget {
        return Err(Refusal::SharedBudget);
    }
    Ok(())
}

/// Whether the bridge can take `bytes` more now (and counts why not).
pub(crate) fn takes(memory: Option<[u64; 4]>, bytes: u64) -> bool {
    if !on() {
        return false;
    }
    match decide(
        memory,
        HELD[1].load(Relaxed),
        bytes,
        limit(),
        keep(),
        crate::residency::pressured(),
    ) {
        Ok(()) => true,
        Err(why) => {
            REFUSED[why as usize].fetch_add(1, Relaxed);
            false
        }
    }
}

/// Whether the texture pass may make textures past the card's line because
/// the bridge will take them: asked with a margin of 64 MiB, the size of a
/// large texture, since the pass does not know the next one's yet.
pub(crate) fn open(memory: Option<[u64; 4]>) -> bool {
    on() && decide(
        memory,
        HELD[1].load(Relaxed),
        64 * MIB,
        limit(),
        keep(),
        crate::residency::pressured(),
    )
    .is_ok()
}

/// Whether the bridge holds nine tenths of its limit or more: its own
/// textures may then be let go when idle, as the card's are, so that new
/// ones still find room.
pub(crate) fn crowded() -> bool {
    HELD[1].load(Relaxed) >= limit() / 10 * 9
}

/// The card's rule for letting idle textures go while the bridge is open
/// (`crate::resource::let_go_idle`): `inner` is the rule without it
/// (`crate::host::vram_keep_below`), which returns how long a texture must
/// have been idle and how many bytes may go.
///
/// Without the bridge, a card in the band around its line lets textures idle
/// for 5 s go (1.5 s past it), and when one is used again its copy is made
/// and uploaded again by the processor: in a session on an RTX A4000 Laptop
/// (1 December), 135,851 copies (12.9 GB) let go and 44 GB uploaded, with
/// texture refreshes at 33.5 ms a frame on all threads of a processor that
/// was the limit. While the bridge takes new textures, the card has no need
/// to make room for them: in that band it keeps idle ones for ten minutes,
/// as below the line, and lets go only once it is past the band.
pub(crate) fn keep_below(
    budget: u64,
    used: u64,
    line: u64,
    inner: impl Fn(u64, u64, u64) -> (u64, u64),
) -> (u64, u64) {
    const KEPT_MS: u64 = 600_000;
    if budget > 0 && used < line.saturating_add(budget / 100 * 5) {
        (KEPT_MS, u64::MAX)
    } else {
        inner(budget, used, line)
    }
}

/// Whether the sweep behind flights is to come often (every 1.5 s, each
/// one settling everything in the air first) for the card: without the
/// bridge, whenever the card is at its line (`card_at_line`); with it open,
/// only once the card is past its budget, since new textures no longer wait
/// for room on the card.
pub(crate) fn card_pressed(memory: Option<[u64; 4]>, card_at_line: bool) -> bool {
    if !card_at_line || !open(memory) {
        return card_at_line;
    }
    memory.is_none_or(|[budget, used, ..]| used >= budget)
}

/// The heap a bridged texture is made in: the PC's memory, which the card
/// reads over the bus and the processor does not map (a texture of the
/// driver's own layout may only be in a custom heap without processor
/// access).
pub(crate) fn heap() -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        CreationNodeMask: 0,
        VisibleNodeMask: 0,
    }
}

/// Whether a resource is the bridge's: committed in its heap ([`heap`]), or
/// cut from one of its blocks (`crate::pool::bridged_texture`, which marks
/// it, for a runtime on which a placed resource does not say its heap).
pub(crate) fn in_pc_memory(resource: &ID3D12Resource) -> bool {
    if crate::pool::in_bridge_block(resource) {
        return true;
    }
    let mut props = D3D12_HEAP_PROPERTIES::default();
    // SAFETY: a live resource; fails for placed and reserved ones.
    if unsafe { resource.GetHeapProperties(Some(&mut props), None) }.is_err() {
        return false;
    }
    props.Type == D3D12_HEAP_TYPE_CUSTOM && props.MemoryPoolPreference == D3D12_MEMORY_POOL_L0
}

/// The bytes a texture of `desc` takes (0 if the device does not say).
pub(crate) fn bytes_of(device: &ID3D12Device, desc: *const D3D12_RESOURCE_DESC) -> u64 {
    // SAFETY: the caller passes a whole description in the host layout.
    let info = unsafe { device.GetResourceAllocationInfo(0, &[*desc]) };
    if info.SizeInBytes == u64::MAX {
        0
    } else {
        info.SizeInBytes
    }
}

/// A bridged texture was made: counted while it lives ([`let_go`] when it
/// goes), and said in the log the first time and every 2,000th.
pub(crate) fn made(bytes: u64) {
    HELD[0].fetch_add(1, Relaxed);
    HELD[1].fetch_add(bytes, Relaxed);
    let n = MADE[0].fetch_add(1, Relaxed) + 1;
    MADE[1].fetch_add(bytes, Relaxed);
    if n == 1 || n.is_multiple_of(2000) {
        tracing::info!(
            made = n,
            held = HELD[0].load(Relaxed),
            held_mb = HELD[1].load(Relaxed) / MIB,
            "unified memory bridge: a texture that did not fit on the card was made in the PC's memory"
        );
    }
}

/// A bridged texture was let go.
pub(crate) fn let_go(bytes: u64) {
    HELD[0].fetch_sub(1, Relaxed);
    HELD[1].fetch_sub(bytes, Relaxed);
}

/// The driver refused a texture in the PC's memory: the caller makes it on
/// the card instead. After [`FAILURES_ALLOWED`] the bridge turns itself off.
pub(crate) fn failed(error: &windows::core::Error) {
    let n = FAILED.fetch_add(1, Relaxed) + 1;
    if n == 1 {
        tracing::warn!(error = %error, "unified memory bridge: the driver refused a texture in the PC's memory; made on the card");
    }
    if n >= FAILURES_ALLOWED && !BROKEN.swap(true, Relaxed) {
        tracing::warn!(
            failed = n,
            "unified memory bridge: off for the rest of the run, the driver refuses its textures"
        );
    }
}

/// The bridge's line for the texture queue's room line in the log.
pub(crate) fn line() -> Option<String> {
    if !std::env::var("VICTORY_UNIFIED").is_ok_and(|v| v.trim() == "1") {
        return None;
    }
    let r = REFUSED.each_ref().map(|a| a.load(Relaxed));
    Some(format!(
        "unified memory bridge: {} textures, {} MB in the PC's memory (limit {} MB); {} made, {} MB, since the start; \
         not taken: {} at its limit, {} for the shared budget, {} while the PC ran short; {} refused by the driver{}",
        HELD[0].load(Relaxed),
        HELD[1].load(Relaxed) / MIB,
        limit() / MIB,
        MADE[0].load(Relaxed),
        MADE[1].load(Relaxed) / MIB,
        r[Refusal::Limit as usize],
        r[Refusal::SharedBudget as usize],
        r[Refusal::HostPressure as usize],
        FAILED.load(Relaxed),
        if BROKEN.load(Relaxed) { " (off)" } else { "" },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = MIB;

    /// The shared group as the RTX A4000 Laptop's run of 1 December reported
    /// it on a PC of 128 GB: a budget of 103,437 MB, 5,636 MB in use.
    fn a4000() -> Option<[u64; 4]> {
        Some([7250 * MB, 7300 * MB, 103_437 * MB, 5636 * MB])
    }

    #[test]
    fn takes_while_under_its_limit_and_the_shared_budget() {
        assert_eq!(
            decide(a4000(), 0, 16 * MB, 24 * GIB, 8 * GIB, false),
            Ok(())
        );
        assert_eq!(
            decide(
                a4000(),
                24 * GIB - 16 * MB,
                16 * MB,
                24 * GIB,
                8 * GIB,
                false
            ),
            Ok(())
        );
    }

    #[test]
    fn stops_at_its_limit() {
        assert_eq!(
            decide(a4000(), 24 * GIB, 1, 24 * GIB, 8 * GIB, false),
            Err(Refusal::Limit)
        );
    }

    #[test]
    fn keeps_part_of_the_shared_budget_free() {
        // A 16 GB PC: Windows gives the shared group half of it.
        let small = Some([7250 * MB, 7000 * MB, 7111 * MB, 4876 * MB]);
        assert_eq!(
            decide(small, 0, 64 * MB, 24 * GIB, 8 * GIB, false),
            Err(Refusal::SharedBudget)
        );
        assert_eq!(decide(small, 0, 64 * MB, 24 * GIB, 1 * GIB, false), Ok(()));
    }

    #[test]
    fn takes_nothing_while_the_pc_runs_short() {
        assert_eq!(
            decide(a4000(), 0, 1, 24 * GIB, 8 * GIB, true),
            Err(Refusal::HostPressure)
        );
    }

    #[test]
    fn takes_nothing_without_the_memory_figures() {
        assert_eq!(
            decide(None, 0, 1, 24 * GIB, 8 * GIB, false),
            Err(Refusal::NoMemory)
        );
    }

    /// On the card with the most memory of its own (not the processor's
    /// graphics): a texture made in the bridge's heap is filled by a copy
    /// on the card and read back whole. Says nothing and passes where there
    /// is no such card.
    #[test]
    fn a_texture_in_the_pcs_memory_is_written_and_read_by_the_card() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Dxgi::Common::*;
        use windows::Win32::Graphics::Dxgi::*;
        use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
        use windows::core::Interface;
        const W: u32 = 256;
        const H: u32 = 128;
        const PITCH: u32 = W * 4;
        const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R8G8B8A8_UNORM;
        // SAFETY: plain object creation and use on a device of our own; every
        // mapped range is the size it was made with.
        unsafe {
            let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
                return;
            };
            let mut best: Option<(usize, IDXGIAdapter1, String)> = None;
            let mut i = 0;
            while let Ok(adapter) = factory.EnumAdapters1(i) {
                i += 1;
                let Ok(desc) = adapter.GetDesc1() else {
                    continue;
                };
                if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    continue;
                }
                let name = String::from_utf16_lossy(&desc.Description)
                    .trim_end_matches('\0')
                    .to_owned();
                if best
                    .as_ref()
                    .is_none_or(|(own, ..)| desc.DedicatedVideoMemory > *own)
                {
                    best = Some((desc.DedicatedVideoMemory, adapter, name));
                }
            }
            let Some((own, adapter, name)) = best else {
                return;
            };
            let mut device: Option<ID3D12Device> = None;
            if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).is_err() {
                return;
            }
            let device = device.unwrap();
            let mut arch = D3D12_FEATURE_DATA_ARCHITECTURE::default();
            device
                .CheckFeatureSupport(
                    D3D12_FEATURE_ARCHITECTURE,
                    (&raw mut arch).cast(),
                    size_of_val(&arch) as u32,
                )
                .unwrap();
            eprintln!(
                "{name}: {} MB of its own, memory shared with the processor: {}",
                own >> 20,
                arch.UMA.as_bool()
            );

            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: W.into(),
                Height: H,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: FORMAT,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            assert!(bytes_of(&device, &desc) >= u64::from(PITCH * H));
            // A committed texture (one too large for a block), then one placed in a block as
            // `crate::pool::bridged_texture` makes them.
            for in_block in [false, true] {
                let mut texture: Option<ID3D12Resource> = None;
                if in_block {
                    let mut block: Option<ID3D12Heap> = None;
                    device
                        .CreateHeap(
                            &D3D12_HEAP_DESC {
                                SizeInBytes: 64 << 20,
                                Properties: heap(),
                                Alignment: 0,
                                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
                            },
                            &mut block,
                        )
                        .expect("a block of the PC's memory for textures");
                    device
                        .CreatePlacedResource(
                            block.as_ref().unwrap(),
                            64 << 10,
                            &desc,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            None,
                            &mut texture,
                        )
                        .expect("a texture placed in a block of the PC's memory");
                } else {
                    device
                        .CreateCommittedResource(
                            &heap(),
                            D3D12_HEAP_FLAG_NONE,
                            &desc,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            None,
                            &mut texture,
                        )
                        .expect("a texture in the PC's memory");
                }
                let texture = texture.unwrap();
                // (A placed one says its heap's properties too on this runtime; the
                // pool's mark is there for one that does not.)
                assert!(in_pc_memory(&texture), "a texture of the bridge's is known as one");

                let buffer = |kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES| {
                    let mut made: Option<ID3D12Resource> = None;
                    device
                        .CreateCommittedResource(
                            &D3D12_HEAP_PROPERTIES {
                                Type: kind,
                                ..Default::default()
                            },
                            D3D12_HEAP_FLAG_NONE,
                            &D3D12_RESOURCE_DESC {
                                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                                Width: u64::from(PITCH * H),
                                Height: 1,
                                DepthOrArraySize: 1,
                                MipLevels: 1,
                                SampleDesc: DXGI_SAMPLE_DESC {
                                    Count: 1,
                                    Quality: 0,
                                },
                                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                                ..Default::default()
                            },
                            state,
                            None,
                            &mut made,
                        )
                        .unwrap();
                    made.unwrap()
                };
                let upload = buffer(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ);
                let readback = buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
                let pattern: Vec<u8> = (0..PITCH * H)
                    .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
                    .collect();
                let mut at = std::ptr::null_mut();
                upload.Map(0, None, Some(&mut at)).unwrap();
                std::ptr::copy_nonoverlapping(pattern.as_ptr(), at.cast::<u8>(), pattern.len());
                upload.Unmap(0, None);

                let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: FORMAT,
                        Width: W,
                        Height: H,
                        Depth: 1,
                        RowPitch: PITCH,
                    },
                };
                let placed = |b: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(b),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: footprint,
                    },
                };
                let whole = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: 0,
                    },
                };
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                        ..Default::default()
                    })
                    .unwrap();
                let allocator: ID3D12CommandAllocator = device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .unwrap();
                let list: ID3D12GraphicsCommandList = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .unwrap();
                list.CopyTextureRegion(&whole, 0, 0, 0, &placed(&upload), None);
                list.ResourceBarrier(&[crate::host::transition(
                    &texture,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list.CopyTextureRegion(&placed(&readback), 0, 0, 0, &whole, None);
                list.Close().unwrap();
                queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
                let event = CreateEventW(None, false, false, None).unwrap();
                queue.Signal(&fence, 1).unwrap();
                fence.SetEventOnCompletion(1, event).unwrap();
                WaitForSingleObject(event, INFINITE);
                device.GetDeviceRemovedReason().unwrap();

                let mut at = std::ptr::null_mut();
                readback.Map(0, None, Some(&mut at)).unwrap();
                let back = std::slice::from_raw_parts(at.cast::<u8>(), pattern.len()).to_vec();
                readback.Unmap(0, None);
                assert!(
                    back == pattern,
                    "the texture in the PC's memory did not hold what was copied into it (in a block: {in_block})"
                );
                eprintln!(
                    "in the PC's memory, {}: written and read back whole",
                    if in_block {
                        "placed in a block"
                    } else {
                        "committed"
                    }
                );
            }
        }
    }

    /// The card's rule as `crate::host::vram_keep_below` gives it, for the
    /// cases below: 5 s in the band, 1.5 s past it.
    fn without(budget: u64, used: u64, line: u64) -> (u64, u64) {
        let step = budget / 100;
        if used < line - 2 * step {
            (600_000, u64::MAX)
        } else if used < line + 5 * step {
            (5_000, used - (line - 5 * step))
        } else {
            (1_500, used - (line - 5 * step))
        }
    }

    #[test]
    fn with_the_bridge_the_card_keeps_idle_textures_in_its_band() {
        // The room line of 1 December: 5,800 MB of a budget of 7,250 MB.
        let (budget, line) = (7250 * MB, 5800 * MB);
        // At the line: kept, where without the bridge 5 s of idling let them go.
        assert_eq!(without(budget, line, line).0, 5_000);
        assert_eq!(keep_below(budget, line, line, without), (600_000, u64::MAX));
        // Past the band (line + 5 % of the budget): the rule without it.
        let past = line + 400 * MB;
        assert_eq!(
            keep_below(budget, past, line, without),
            without(budget, past, line)
        );
        // Under the line: the same as without.
        assert_eq!(
            keep_below(budget, 4000 * MB, line, without),
            (600_000, u64::MAX)
        );
    }

    #[test]
    fn the_default_limit_follows_the_pc() {
        assert_eq!(default_limit(128 * GIB), 24 * GIB);
        assert_eq!(default_limit(32 * GIB), 8 * GIB);
        assert_eq!(default_limit(2 * GIB), GIB);
    }
}
