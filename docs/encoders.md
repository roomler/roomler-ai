# Encoders & the Video Pipeline

Everything between the remote host's framebuffer and the viewer's canvas: capture
backends, the **cell matrix** a host advertises and how the viewer resolves it, the
probe that discovers it, the encoder cascade per platform, rate control, and the
browser decode paths. Agent side lives in `agents/roomlerd/src/{capture,encode}/`;
viewer side in `ui/src/composables/{useRemoteControl,videoCells}.ts` + `ui/src/workers/`.
*As of 0.4.87 (FR-77 P0–P4, 2026-09-08).* The design record with every decision's
pros and cons is [`docs/fr/FR-77-encoder-chroma-matrix.md`](fr/FR-77-encoder-chroma-matrix.md);
the words below are the glossary's ([`CONTEXT.md`](../CONTEXT.md)).

| Word | Meaning | Example |
|---|---|---|
| **codec** | the bitstream family | H.264 · HEVC · AV1 · VP9 |
| **backend** | what produces it | NVENC · QSV · AMF · VideoToolbox · VAAPI · D3D12 · Vulkan · Media Foundation · openh264 · libvpx |
| **encoder** | codec × backend, an FFmpeg name | `hevc_nvenc`, `vp9_vaapi` |
| **chroma format** | how much colour the bitstream keeps | 4:2:0 (`yuv420`) · 4:4:4 (`yuv444`, "crisp text") |
| **cell** | codec × chroma format — what a session actually asks for | HEVC 4:4:4 |
| **probe** | the real-bytes trial that proves a cell on a host | `roomlerd caps-probe` |
| **probe cache** | the remembered answer of the last probe, kept only under the build, hardware, drivers and settings that produced it | `caps-cache.json` |
| **denylist** | cells a device must not open or advertise — the kill switch | `hevc_qsv:yuv444` |
| **learned deny** | a cell this host stopped opening because a probe child died in it, kept only in the probe cache and tested again when the key changes | `hevc_vulkan:yuv420` |

## The pipeline

```mermaid
flowchart LR
    subgraph host["Controlled host (roomlerd)"]
        CAP["Capture<br/>WGC · DXGI · scrap · GDI · X11"]
        CVT["Convert<br/>BGRA→NV12 / I420 / I444 / VUYX<br/>FP16→BGRA (HDR/ACM) · downscale ≥3.5 Mpx"]
        ENC["Encode<br/>MF · FFmpeg (NVENC · QSV · AMF · VideoToolbox · VAAPI)<br/>OpenH264 · libvpx VP9"]
        RCTL["Rate control<br/>REMB / AIMD / decode-stat<br/>/ encode-pressure / flip-profile"]
    end

    subgraph net["Transport"]
        RTP["RTP track<br/>(SRTP, jitter-buffered)"]
        DC["Reliable DataChannel<br/>(H.264 · HEVC · AV1 · VP9, 4:2:0 or 4:4:4)"]
    end

    subgraph viewer["Browser viewer"]
        VID["&lt;video&gt; element"]
        WCK["WebCodecs VideoDecoder<br/>worker → OffscreenCanvas"]
    end

    CAP --> CVT --> ENC --> RTP & DC
    RCTL -.-> ENC
    RTP --> VID
    DC --> WCK
    WCK -.->|"rc:decodestat feedback"| RCTL
```

Two transport families with different latency behaviour:

- **RTP track** — standard WebRTC video. Simple and universal, but every frame
  passes the browser's jitter buffer. Up to 0.4.138, Chrome held damage-driven
  frames for 193 ms on average. Since 0.4.139 two fixes take that back:
  - the agent offers `playout-delay` 0/0 by default (FR-98 C6), so Chrome holds
    a frame for 0.1 ms;
  - each frame carries its own capture time, not the previous frame's (#2284),
    so a browser that never negotiates the extension holds frames for a few ms.

  Measured on a release, the RTP track's L4 (input to photon) is p50 37 ms with
  C6 and 52 ms without it. The cells, and the third fault found on this track
  (#2283), are in [FR-98 §9](fr/FR-98-input-to-photon-budget.md#9-field-verification-log).
- **Reliable DataChannel bitstream** — the agent sends encoded access units over
  an ordered DC; a worker feeds WebCodecs and paints an OffscreenCanvas. This
  bypasses the jitter buffer entirely and is how HEVC, AV1, VP9 and low-latency
  H.264 ship, in either chroma format.

## Codec × backend × platform

One build per OS and architecture carries **every** hardware backend FFmpeg offers
for that platform; the probe below discovers at runtime which ones the host can
open. That was decided by a measurement, not a preference — every wrapper is under
1 MB against a 35 MiB `roomlerd.exe` (ADR
[0001](adr/0001-encoder-backends-compiled-in-discovered-at-runtime.md)).

| Codec | Windows | Linux x86_64 | macOS arm64 | Notes |
|---|---|---|---|---|
| **H.264** | MF HW MFTs → MF SW MFT · FFmpeg `h264_nvenc → h264_qsv → h264_amf → h264_d3d12va → h264_vulkan` · OpenH264 | FFmpeg `h264_nvenc → h264_qsv → h264_amf → h264_vaapi → h264_vulkan` · OpenH264 | FFmpeg `h264_videotoolbox` · OpenH264 | the universal baseline; RTP or DC; 4:4:4 on NVENC (`high444p`) |
| **HEVC** | FFmpeg `hevc_nvenc → hevc_qsv → hevc_amf → hevc_d3d12va` (`hevc_vulkan` denied, #3267) · MF HEVC | FFmpeg `… → hevc_vaapi → hevc_vulkan` | FFmpeg `hevc_videotoolbox` | DC-only; 4:4:4 on NVENC (RExt), on QSV/VAAPI/Vulkan behind the denylist |
| **AV1** | FFmpeg `av1_nvenc → av1_qsv → av1_amf → av1_d3d12va → av1_vulkan` · MF AV1 | FFmpeg `… → av1_vaapi → av1_vulkan` | — (`av1_videotoolbox` is not in the registry on current SDKs) | DC-only; 4:2:0 only, every backend; fail-closed; every packet leaves with a temporal-delimiter OBU (`av1_vulkan` omits it — §Hardware frames) |
| **VP9** | FFmpeg `vp9_qsv` · libvpx | FFmpeg `vp9_qsv → vp9_vaapi` · libvpx | libvpx | 4:4:4 on QSV/VAAPI (profile 1, packed VUYX) behind the denylist; libvpx profile 1 is the software 4:4:4 cell everywhere |
| **Opus (audio)** | WASAPI loopback → Opus | PulseAudio monitor → Opus | not implemented | opt-in per session; 48 kHz stereo, 20 ms |

The cascade order is one table per codec in `encode/ffmpeg/encoder.rs`
(`HEVC_ENCODER_NAMES` …): the vendor SDKs first, then `*_videotoolbox`, then
the vendor-neutral rungs `*_vaapi → *_d3d12va → *_vulkan` (FR-78) — a name that
is not in the platform's FFmpeg registry, or whose device is absent, fails in
one line and the next rung is tried. Locked by tests
(`hw_frame_names_close_every_cascade`,
`videotoolbox_and_the_hw_frame_rungs_are_appended_never_prepended`).

| Platform | The vendored FFmpeg 9.0.1 (LGPL, `--disable-everything` + exactly the encoders the tables name; since FR-85 P4c also the software `h264` decoder and the `aac` encoder the screen recorder needs, and never an `hevc` decoder) | Linkage |
|---|---|---|
| Windows x86_64 | the ten vendor encoders (`h264/hevc/av1 × nvenc/qsv/amf` + `vp9_qsv`) + `h264/hevc/av1_d3d12va` + `h264/hevc/av1_vulkan` (sixteen), plus the `h264` decoder and the `aac` encoder, an overlay port over the pinned vcpkg baseline; D3D12 and Vulkan are dlopen'd by FFmpeg (`d3d12.dll`, `vulkan-1.dll`), so the static tree carries no import for either | static (`x64-windows-static-md`) — see [`lgpl-relink.md`](lgpl-relink.md) |
| Linux x86_64 | the same ten + `h264/hevc/av1/vp9_vaapi` + `h264/hevc/av1_vulkan` (seventeen), plus the `h264` decoder and the `aac` encoder, from source; **libva + libdrm built into the tree** and bundled with the libav* in the `.deb` (no `Depends` on the system's libva — why is under *Hardware frames*); `libvulkan.so.1` is dlopen'd, never a DT_NEEDED | shared, the agent's private lib dir via RPATH; the VA driver and the Vulkan ICD are the host's |
| macOS arm64 | `h264/hevc/av1_videotoolbox`, plus the `h264` decoder and the `aac` encoder (~3.0 MB of dylibs), built with `--disable-autodetect` so nothing Homebrew is baked in | shared dylibs in the app bundle |
| Linux arm64 | from 0.4.170 (FR-97 P7a): `h264/hevc/av1_nvenc` + `h264/hevc/av1/vp9_vaapi` + `h264/hevc/av1_vulkan` (ten), plus the `h264` decoder and the `aac` encoder, the Linux x86_64 tree built on an arm64 runner without qsv and amf (neither ships an arm64 Linux runtime); libva + libdrm in the tree, searching `/usr/lib/aarch64-linux-gnu/dri`. Where nothing opens (an Asahi Mac, a GPU-less server) the probe finds no hardware and video stays on OpenH264 + libvpx. **NVENC is proven on arm64** (FR-122, 0.4.189, an NVIDIA GB10): `h264_nvenc` and `hevc_nvenc` in 4:2:0 and 4:4:4 and `av1_nvenc`, sessions on H.264 4:4:4 and AV1, a recording in H.264 + AAC ([FR-122 §8](fr/FR-122-arm64-linux-hardware-cell.md#8-field-verification-log)); VAAPI and Vulkan on arm64 ship unproven. Before 0.4.170: no FFmpeg | shared, bundled in the `.deb` and the tarball like x86_64's |

> [!IMPORTANT]
> **NVENC needs NVIDIA driver 530.41 or newer on Linux, 570.0 on Windows.**
> FFmpeg opens NVENC only when the driver's highest NVENC API is at least the
> SDK the build was compiled against, so the header pin *is* the floor. Linux
> takes `nv-codec-headers` 12.1.14.0 (the vendor jobs' pin, the oldest FFmpeg
> 9.0.1 builds against); Windows takes 13.0.19.0 (the vcpkg baseline's
> `ffnvcodec`). Below the floor the probe advertises no NVENC cell and the
> cascade's next rung serves. The Linux trees pinned 13.1 (driver 610.00) until
> FR-122 P0c, which cost NVENC on NVIDIA's R580 long-term branch and on AWS's
> G5g image (595). Each Linux vendor job now asserts the floor in the binary it
> built ([FR-122 §3.2](fr/FR-122-arm64-linux-hardware-cell.md#32-the-nvenc-driver-floor-p0c)).

> [!NOTE]
> **In a container, NVENC also needs the driver's video libraries.** The NVIDIA
> Container Toolkit mounts `libnvidia-encode.so.1` and `libnvcuvid.so.1` only for
> the `video` driver capability (`NVIDIA_DRIVER_CAPABILITIES`; the toolkit's
> default is `compute,utility`). Without them FFmpeg cannot load NVENC, so the
> probe advertises no NVENC cell on a GPU that has one. Give the container
> `compute,utility,video` (or `all`). Where that is not yours to set, as on a
> rented GPU, the host driver's own packages at its exact version can supply the
> two libraries ([FR-122 §3.1](fr/FR-122-arm64-linux-hardware-cell.md#31-the-rig),
> found on a rented DGX Spark).

## The cell matrix a host advertises (FR-77 P1)

The probe opens **every encoder** in cascade order, not the first that works,
and for the names FFmpeg can open in 4:4:4 (`h264_nvenc`, `hevc_nvenc`,
`hevc_qsv`, `vp9_qsv`, `hevc_vaapi`, `vp9_vaapi`) the 4:4:4 form too. What
opened is the host's cell matrix, advertised in the hello as
`AgentCaps.video_cells` — `{codec, backend, chroma[], hw}` per encoder, wire
strings from `models::{VideoCodec, VideoBackend, ChromaFormat}`
(`crates/remote_control/src/models.rs`), unknown names ignored by older readers —
plus `probe_ms` and `probe_cached`.

| Rule | Why |
|---|---|
| The legacy fields (`hw_encoders`, `codecs`, `transports`, `hevc_chroma`, `vp9_chroma`) keep their exact pre-FR-77 meaning — the FIRST backend in cascade order that opens | a session still cascades in that order, and a viewer older than FR-77 reads nothing else; `data-channel-vp9-444` stays on the wire although it carries both chroma formats |
| `hw` is verified, never assumed | NVENC / AMF / VideoToolbox / VAAPI are hardware by construction; a QSV open proves hardware only on the oneVPL build (FFmpeg's internal MFX session filters `MFX_IMPL_TYPE_HARDWARE`), which `qsv_is_hardware_by_construction` detects by `av1_qsv` being registered (libvpl-only); the native MF cell reports what its cascade landed on |
| A 4:4:4 cell is **opened**, never asserted by name | the pre-FR-77 code advertised `hevc_chroma: yuv444` for any `hevc_nvenc`; now the legacy field says 4:4:4 only when that open succeeded |
| `h264_nvenc` 4:4:4 sets `profile=high444p` | `rext` is HEVC's profile and h264_nvenc rejects it at open, which would read as "cannot do 4:4:4" |
| **The denylist** = the kill switch, both chroma forms: a `name:chroma` cell on it is never opened nor advertised — by the probe AND by a session (`cells::names_420` / `names_444` are the cascade minus the list; the probe and every session constructor read them). Built-in: `hevc_qsv:yuv444, hevc_vaapi:yuv444, vp9_qsv:yuv444, vp9_vaapi:yuv444, hevc_vulkan:yuv444`, and two 4:2:0 cells. `av1_vulkan:yuv420`: its frames do not decode (dav1d fails every frame header, libaom aborts, Chrome paints garbage), reproduced with the FFmpeg CLI's own `av1_vulkan` on the same NVIDIA GPU, an FFmpeg 9.0.1 / driver defect, §Hardware frames. `hevc_vulkan:yuv420`, on Windows only: from driver 32.0.21043 AMD's `amdenc64.dll` faults on the open, in the base probe's child, which costs the host every hardware cell ([#3267](https://github.com/gjovanov/roomler-ai/issues/3267)) | each unproven 4:4:4 cell leaves the list on a field pass; CORPLAP-3's Intel runtime died on the first VUYX open. `encoder_cells_deny` (config, env `ROOMLERD_ENCODER_CELLS_DENY`, pushable through remote config; a change takes effect at the next daemon start) **replaces** the default; `none` denies nothing. Until 0.4.87 it gated only the 4:4:4 open; until 0.4.90 only the probe and the 4:4:4 list read it at all — a 4:2:0 session cascade opened a denied `hevc_vaapi` on jupiter while the hello advertised only the Vulkan cells (FR-78 P3) |
| AV1, AMF, VideoToolbox and Media Foundation are never asked for 4:4:4 | `av1_nvenc` hard-errors on it and every other AV1 backend lists 4:2:0 only; AMF has no 4:4:4 surface; VideoToolbox HEVC has only Main / Main10 / Main42210; `*_mf` takes NV12 — locked by a test against the vocabulary |

What the fleet advertised on 0.4.88 (server records, 2026-09-08; the D3D12 and
Vulkan cells are FR-78's; the two arm64 rows are FR-122's, on 0.4.189 and 0.4.208):

| Host | Cells | Probe |
|---|---|---|
| dev box (RTX 5090 Laptop + Radeon 610M, Windows) | `h264/openh264` · `h264/mf` · `hevc/nvenc` 4:2:0+**4:4:4** · `hevc/amf` · `hevc/d3d12` · `hevc/vulkan` · `av1/nvenc` · `av1/vulkan` · `h264/nvenc` 4:2:0+**4:4:4** · `h264/amf` · `h264/d3d12` · `h264/vulkan` · `vp9/libvpx` 4:2:0+4:4:4 | 6.1 s |
| CORPLAP-3 (Intel Meteor Lake iGPU, Windows) | `h264/openh264` · `h264/mf` · `vp9/qsv` · `hevc/d3d12` · `av1/qsv` · `h264/qsv` · `vp9/libvpx` — the Intel driver refuses FFmpeg's D3D12 H.264/AV1 configuration and has no Vulkan encode queue | 6.8 s |
| MacBook (M-series) | `h264/openh264` · `hevc/videotoolbox` · `h264/videotoolbox` · `vp9/libvpx` | 0.1 s |
| jupiter (AMD Raphael / VCN 3.1, Linux, `RADV_PERFTEST=video_encode` in the daemon's environment) | `h264/openh264` · `hevc/vaapi` · `hevc/vulkan` · `h264/vaapi` · `h264/vulkan` · `vp9/libvpx` — RADV refuses AV1 (VCN 3.1 has no AV1 encode) | 0.15 s |
| zeus (the same silicon, without the flag) | `h264/openh264` · `hevc/vaapi` · `h264/vaapi` · `vp9/libvpx` — RADV exposes Vulkan encode only under `RADV_PERFTEST=video_encode` | 0.2 s |
| the WSL sibling (RTX through WSL's libcuda) | `h264/openh264` · `hevc/nvenc` 4:2:0+4:4:4 · `av1/nvenc` · `h264/nvenc` 4:2:0+4:4:4 · `vp9/libvpx` — its four software Vulkan ICDs open and refuse | 5.9 s |
| mars (no GPU, Linux) | `h264/openh264` · `vp9/libvpx` | 0.5 s |
| a rented DGX Spark (NVIDIA GB10, arm64 Linux, driver 580; 2026-10-30) | `h264/openh264` · `hevc/nvenc` 4:2:0+4:4:4 · `av1/nvenc` · `h264/nvenc` 4:2:0+4:4:4 · `vp9/libvpx` — sessions proven on `h264/nvenc` 4:4:4 and `av1/nvenc` | 3.0 s |
| an AWS g5g (NVIDIA T4G, arm64 Linux, driver 595; 2026-11-10, on 0.4.208) | `h264/openh264` · `hevc/nvenc` 4:2:0+4:4:4 · `hevc/vulkan` · `h264/nvenc` 4:2:0+4:4:4 · `h264/vulkan` · `vp9/libvpx` — no AV1: the T4G has no AV1 encoder, and `av1_vulkan` is on the denylist. Sessions proven on `hevc/nvenc` and on `h264/nvenc`, each in 4:2:0 and in 4:4:4; the two Vulkan cells opened and no session ran on them | 2.9 s (18.9 s on the box's first start, 16.3 s of it opening `hevc_vulkan`) |

The probe's cost grew with the device walk (the dev box 4.3 → 6.1 s, WSL 2.5 →
5.9 s); the cache pays it once per build, driver and hardware.

## The cell table: the hello's encoder fields from one table (FR-135 R9)

Every cell the agent can advertise is one row of `CELLS`
(`agents/roomlerd/src/encode/cell_table.rs:589`): codec × backend × chroma, 36 rows, in
the order the probe opens them. A host's probe adds an overlay of proof, and `derive`
(`cell_table.rs:1008`) writes from the two the six fields a probe answers: `hw_encoders`,
`codecs`, `transports`, `vp9_chroma`, `hevc_chroma` and `video_cells`.

**With `cell_table` off, its default, it drives nothing** (with it on, R10's first part:
[below](#with-cell_table-on-the-hello-the-pick-and-the-rtp-track-read-the-rows-fr-167-r10a)).
`compute_caps_with` (`agents/roomlerd/src/encode/caps.rs:4064`)
makes every open it made before and records what it found in `ProbeFindings`
(`cell_table.rs:639`). `assemble` (`caps.rs:4655`) writes the real hello from that, with
the pushes the probe used to make inline, in the same order and on the same conditions.
The table derives beside it, and `shadow` (`caps.rs:4475`, `cell_table.rs:1466`) compares
the two once per process and touches nothing. **The evidence is the gate**, which proves the
two byte-identical on every host class below. The shadow's warning is not evidence: on a real
probe it runs in the caps-probe child, whose stdout the daemon reads only for its report line
(`caps.rs:1818`) and whose own log is not a service log, so the warning reaches no uploaded
log. On a cached probe the daemon's only shadow is its driver-free `compute_caps(false,
false)` (`caps.rs:3342`), which agrees by construction. No `cell table:` line in
`agent_logs` therefore says nothing about a host. That is FR-70 M3a's pattern without its
count. Readers move onto the rows in
R10 ([FR-135 §6.5](fr/FR-135-one-rc-media-pipeline.md#65-encoder-and-codec-choice-one-source-of-truth)).

```mermaid
flowchart LR
    subgraph child["probe child: compute_caps_with"]
        OP["every open, unchanged"] --> PF["ProbeFindings<br/>what opened, MF's verdicts,<br/>qsv_hw, ALLOW_SW_HEAVY, VP9_CHROMA"]
    end
    PF --> AS["caps::assemble"]
    AS --> HELLO["rc:agent.hello, unchanged"]
    PF --> PR["proofs: a CellProof per row"]
    CELLS["CELLS: 36 rows"] --> DV["derive"]
    PR --> DV
    DV -. "shadow: compared once, in the probe child" .-> AS
    DV --> DIV["divergences: FR-135 §5.7's Dv rows"]
    FIX["tests/fixtures/cell-table.hellos.json<br/>17 hosts"] --> GATE["the gate"]
    AS --> GATE
    DV --> GATE
```

| Column | What it holds | Where the code holds it |
|---|---|---|
| `id` | the cell's stable name in the denylist's spelling: `hevc_qsv:yuv420`, `hevc_d3d12va:yuv420`, `h264_mf:yuv420`, `vp9_libvpx:yuv444`, and `h264_openh264:yuv420`, which no list names yet | the cascade tables, `cells::MF_*`, `cells::LIBVPX_VP9` |
| `codec`, `backend`, `ffmpeg_name`, `chroma` | the cell | `models::VideoBackend::from_ffmpeg_name` |
| `family` | `mf`, `openh264`, `ffmpeg`, `libvpx` | `bench::BuildCaps`'s build line |
| `paths` | `Dc`, `Rtp`, `Recording` | `open_for_codec`: H.264 through MF then OpenH264, HEVC through FFmpeg's cascade then MF, AV1 through MF alone; the recorder's FFmpeg H.264 then OpenH264; the DataChannel pumps |
| `input_forms` | `Cpu` everywhere; `D3d11` on QSV's and NVENC's 4:2:0 (Windows); `IoSurface` on VideoToolbox's 4:2:0 HEVC and H.264 | `gpu_input::gpu_cell`, `vt_input::gpu_cell` |
| `rate_move` | `InPlace { idr }`, `Rebuild`, `RebuildOrInPlace` (QSV under `encoder_inplace_rate`) | `resolve_rate_mode`, `reconfig_forces_idr_for`, libvpx's `EncoderCaps` |
| `rate_factor_pct` | the DataChannel pump's maxrate factor, codec × chroma | `codec_rate_factor_pct` × `chroma_rate_factor_pct`, as `rate_plan` multiplies them |
| `describes` | `Full`, `Partial` (libvpx: matrix and range), `Unwritten`, `Unread` | the reads in FR-130's P1 and P3 |
| `factors` | the feature, the platforms whose release carries it, a driver floor, a drop-in | the vendored FFmpeg jobs' `--enable-encoder` lists, the NVENC floor, `RADV_PERFTEST` |
| `hw` | `Hardware`, `Software`, `ByProbe` (Media Foundation), `ByBuild` (QSV: the oneVPL build) | `assemble`, `qsv_is_hardware_by_construction` |
| `legacy` | how the pre-FR-77 fields spell the row, with every way they differ from its truth: `in_codecs`, `transport`, `hevc_chroma` (P7: 4:4:4 for `hevc_nvenc` alone), `label_on_enumeration` (MF H.264), `hw_from_qsv_build` (FFmpeg's VP9) | `assemble` |

Left out, because nothing in the code holds them yet: the spec's `max_tier`, and in
`CellProof` the frame counts, the decode check, the GPU and shared-device proofs, the VUI
reorder read, the last fault and the build id. A fact a row carries that nobody has
measured says so (`Describes::Unread`, `idr: None`).

### The gate

The composition baseline's pattern: recorded hellos in
`agents/roomlerd/tests/fixtures/cell-table.hellos.json`, one per host class, read by
`agents/roomlerd/src/encode/cell_table/tests.rs`.

| Check | Test | Fails on |
|---|---|---|
| The agent's assembly writes each recorded hello; so do the `base` and `444` children through `candidates_444` and `merge_444`; the table derives it byte for byte; the divergences are the recorded ones | `the_table_derives_every_recorded_hello_byte_for_byte` (`tests.rs:140`) | any change to what a recorded probe makes the hello say, by either path |
| The gate can fail | `one_changed_row_fails_the_gate` (`tests.rs:211`) | a row's `hw`, transport, `codecs` entry, P7 column or MF rule, a row removed, two rows swapped: each must be a mismatch on the hosts that carry it |
| Each column is the code's | `the_ffmpeg_rows_are_the_cascade_tables_in_their_order`, `the_444_rows_are_the_names_the_probe_asks_for_444`, `the_platform_column_is_the_vendored_ffmpeg_builds`, `the_gpu_forms_are_the_cells_that_take_gpu_frames`, `the_rate_factor_column_is_the_rate_plans`, `dv20_…` on an FFmpeg build | a cascade name, a 4:4:4 name, a vendored encoder, a GPU form, a factor or a rate move the table does not hold |
| The fixtures are the wire's | `probed_fields_serialise_as_the_hello_does`, `every_fixture_proof_is_a_row_of_its_platform` | a field spelt or skipped otherwise than `AgentCaps`; a proof with no row, off its platform, or on its own denylist |
| The shadow | `the_shadow_says_once_and_leaves_the_hello_alone`, `the_shadow_takes_a_host_outside_the_table` | a second warn line, a changed hello, or a panic on a host the table has never seen |

**Re-record only when a change is intended**, and say why in the commit message:
`CELL_TABLE_UPDATE=1 cargo test -p roomlerd --lib encode::cell_table`. Each fixture's
`probe` is written by hand from the record its `source` names; `hello` and
`divergences` are recorded from the agent's own code.

| Fixture | Host class | From |
|---|---|---|
| `windows-nvenc-dgpu` | RTX dGPU beside an AMD iGPU | the dev-box row above, less the two Vulkan cells denied since; MF as FR-130 P1 read it there |
| `windows-qsv-office-desktop` | Intel iGPU, QSV HEVC, no AV1 | modelled on FR-135 §5.1's QSV rows |
| `windows-qsv-meteor-lake-laptop` | Intel Meteor Lake, AV1 on QSV, HEVC on D3D12 | the CORPLAP-3 row above |
| `windows-amf-apu` | AMD APU alone | modelled on the dev box's AMD half |
| `windows-guest-no-gpu` | Basic Render guest, software only | FR-135 §5.1's MF H.264 software row |
| `windows-ffmpeg-opted-out` | `ROOMLERD_USE_FFMPEG=0`, MF HEVC on hardware | modelled |
| `windows-allow-sw-heavy` | the office desktop with `ROOMLERD_ALLOW_SW_HEAVY=1` | modelled |
| `windows-qsv-444-asked` | the office desktop with `encoder_cells_deny = none` | modelled: no host has opened these 4:4:4 forms |
| `linux-amd-vaapi-vulkan`, `linux-amd-vaapi` | AMD Raphael with and without `RADV_PERFTEST` | the two AMD rows above |
| `linux-vp9-only` | no GPU: libvpx and OpenH264 | the GPU-less Linux row above |
| `linux-nvenc-wsl` | NVENC through WSL's libcuda | the WSL row above |
| `linux-arm64-nvenc` | NVIDIA GB10, a build with no QSV | the arm64 row above |
| `linux-arm64-vaapi` | arm64 VAAPI | modelled: VAAPI on arm64 ships unproven |
| `macos-videotoolbox` | M-series MacBook | the MacBook row above |
| `headless-no-hardware-probe` | the driver-free answer | `compute_caps(false, false)` |
| `signalling-only-build` | no encoder backend, a Noop host | the no-feature build |

### What the table reads as a divergence today

FR-135 §5.7's rows, against the table. `divergences` (`cell_table.rs:1242`) reads the
per-host ones on every fixture, and the gate holds them to the recorded list. The rest are
tests that read the code against a column.

| Dv | Read as | Where it shows |
|---|---|---|
| Dv1 | a DataChannel pick reads the `codecs` union, not its transport: `data-channel-h264` bound to AV1 | `dv1_a_datachannel_pick_reads_the_union_not_the_transport` |
| Dv2 | `codecs` lists AV1 from an FFmpeg cell that no RTP opener reaches | NVENC hosts (dev box, WSL, arm64), the Meteor Lake laptop |
| Dv3 | the RTP track's codec is patched by rule: a VP8 placeholder no row carries, a refusal by name | `dv3_the_rtp_track_is_patched_not_derived` |
| Dv4 | `mf-h264-hw` over a software cell (read on the dev box's own probe too, master built with `media-hw`), `mf-h265-hw` over software HEVC, `hevc_chroma` silent on a QSV winner's 4:4:4 | dev box, AMD APU, guest; `allow-sw-heavy`; `qsv-444-asked` |
| Dv6 | the VP9 cell's `hw` is the QSV build flag: `vp9_vaapi` reads software on a build with no QSV; the VP9 probe stops at its first opener | `linux-arm64-vaapi`; no recorded host reaches the second |
| Dv7 | Media Foundation's HEVC cell with no DataChannel transport behind it | `windows-ffmpeg-opted-out` |
| Dv10 | OpenH264's cell from the build alone, nothing opened; a label from an enumeration whose activation failed | every host with OpenH264 |
| Dv11 | a denylist entry no gate reads: `h264_openh264:yuv420` changes nothing on the wire | `dv11_a_row_no_gate_reads` |
| Dv12 | a GPU input form whose proof never reaches the wire | QSV and NVENC on Windows, VideoToolbox |
| Dv13 | the fps verdict cache keys a class by encoder name: `hevc_nvenc`'s three cells share one verdict | `dv13_the_fps_class_key_cannot_tell_a_cell_from_its_other_forms` |
| Dv15 | H.264's rows span three paths, each with its own order, plus MF's own cascade inside one row | `dv15_h264_is_four_cascades` |
| Dv16 | none since #3245: the RTP track binds H.264 first, as the table's RTP column does; the DataChannel rank stays best-of | `dv16_the_rtp_track_binds_h264_first_as_the_table_does` |
| Dv19 | a cell whose colour is described in part, not at all or unread, under one host-wide `color-described` | every host |
| Dv20 | `resolve_rate_mode` decides from substrings of the name; the column holds the same answer | `dv20_the_rate_move_column_is_what_resolve_rate_mode_says` (FFmpeg builds) |
| Dv5, Dv8, Dv9 | not here: the viewer's rank, picker and `legacyCells` | R13 |
| Dv14 | not here: `encoder_preference` filters at a session's open | R10 |
| Dv17 | not here: a supervised Mac's worker probe never reaches the root | no source yet |
| Dv18 | in part: a learned deny's fault rides `unavailable["encoder-cells"]` since #3271; a per-row last open has no source | R10 |

With `cell_table` on, Dv1 is closed (a DataChannel binds its transport's codec), Dv14 is
applied on both paths (its DataChannel half since R10b, in the commit that moved the
DataChannel's hello, so the hello never advertises what the pick refuses), and Dv4's `mf-*-hw` labels and Dv7's cell leave the hello with Media
Foundation. The OFF arm still reads every row above, and the gate holds it so.

### With `cell_table` on: the hello, the pick and the RTP track read the rows (FR-167 R10a)

[FR-167's D33](fr/FR-167-rc-media-pipeline-finished.md#d33-r10s-readers-in-the-order-they-flip-and-what-one-open-reports)
moves the table's readers onto its rows in order, behind the media path `cell_table` (off by
default; it stands on `encode_stage`). Its first PR flips four, and retires Media Foundation
from each under D3:

| Reader | With it on | Code |
|---|---|---|
| The hello | the six probed fields rendered by `derive` from every row but Media Foundation's and the answer in force: the daemon holds the answer, never the findings, so its proof is `video_cells` | `cell_table::hello_on`, `proofs_of_answer`, `knobs_of_answer`; written in `Announcer::caps` |
| The pick | at the offer, once the transport is known: a DataChannel binds its transport's codec; the RTP track H.264 first, then AV1 and HEVC, each only with a proven row its open walks; `encoder_preference` filters both | `cell_table::pick`, `binding_at_the_offer` |
| The RTP bind | the binding's codec; no row is the refusal `no_common_codec` on both paths | `binding_at_the_offer`, `rtp_track_unanswerable` |
| The RTP open | the binding's rows in order: OpenH264 for H.264, FFmpeg's HEVC rows by name for HEVC; each `Opened`, `Refused` or `Denied` (the denylist with the learned list, read at the open); none opened is a Noop that `end_no_video` ends by name | `cell_table::open_rtp_rows`, `FfmpegEncoder::new_rtp_named` |

> ⚠️ **D3's cost is the RTP track's hardware.** With it on, no Media Foundation row is in the
> hello, the pick or an open: **every** Windows host's RTP H.264 is OpenH264's, NVENC, QSV and
> AMF hosts included (no FFmpeg H.264 row has the RTP path), `encoder_preference = hardware`
> included, a host whose HEVC was
> Media Foundation's alone loses `h265`, and AV1 on RTP is gone, so a browser with neither H.264
> nor HEVC is refused by name. The DataChannel's cells are FFmpeg's and libvpx's, and unchanged.
> The probe keeps opening Media Foundation in both arms until R10's delete PR, so an OFF session
> keeps it exactly as before. Until D24's read settles RTP's fate, `cell_table` is not canaried
> on a device whose sessions paint over RTP (FR-167 D33).

The ON hello is recorded beside the OFF one: `tests/fixtures/cell-table.hellos.json` carries a
second column per host, `hello_cell_table`, recorded only by intent (`CELL_TABLE_UPDATE=1`, D3 as
the reason). `the_on_hello_is_recorded_and_rendered_byte_for_byte` holds the daemon's rendering
and the table's to it, and `the_on_hello_is_the_off_hello_less_media_foundation` holds it to the
OFF hello less exactly Media Foundation's part: its `video_cells`, its `mf-*-hw` labels and a codec
only it gave. On a host with no Media Foundation cell the two are the same bytes, and
`data-channel-vp9-444` stays on the wire in both.

A session runs the rows only when its own arm and the arm of the last hello the process sent are
both on (`cell_table::arm`), so it never binds from rows no hello it was offered rendered. The
whole path, with its RED and its cells: [rc-media-pipeline.md §15](rc-media-pipeline.md#15-r10-first-part-the-hello-the-pick-and-the-rtp-track-read-the-cell-table-fr-167).

### With `cell_table` on: the DataChannel's pump and open read the binding (FR-167 R10b)

R10's second PR (#5028) flips D33's rows 4 and 5 for the DataChannel, behind the same switch:

| Reader | With it on | Code |
|---|---|---|
| The hello's DataChannel transports | only those the pick binds under the preference `run` resolved: under `software` no FFmpeg DataChannel (every FFmpeg row is hardware), and `data-channel-vp9-444` on libvpx's rows. A transport goes with the `hw_encoders` names the viewer reads as it (`ffmpeg-hevc_*`, `ffmpeg-av1_*`), since the viewer's `agentOffersDcTransport` offers it for such a name whatever `transports` says | `hello_on(caps, preference)`, `viewer_reads_as`, `admits` |
| A DataChannel the ON hello lacks | asked by a viewer of the OFF hello (a page opened before the arm turned, a secondary org's session before its beat): the session runs OFF, refused `cell_table:hello`, served as the OFF hello promised, never `no_common_codec` | `hello_on_carries`, read once at the offer |
| The pump | the family of the binding's first row, at the pump's spawn; `media_pump`'s four arms stay the OFF branch, pinned by a source cell | `peer::dc_on::run`, `cell_table::dispatch` |
| A binding of two families | VP9's, FFmpeg's `vp9_qsv` or `vp9_vaapi` before libvpx: its first row pre-opened at the probe's 480×270, the next family's pump when that fails, `pre_open` on `rc:media-plan` either way | `dc_on::run`, `mixes_families` |
| The stage's open | the binding's rows of the pump's family, each read against the denylist, then the answer in force (`Unproven`), then one named open; a failed row is an arrow by its cell, with its `kind` | `cell_table::bound::open_rows`, `encode_stage_ffmpeg::open_fn`, `VpxOpener::bound`, `FfmpegEncoder::open_row` |

> ⚠️ **A VP9 ask that states no chroma binds each family at its own pump's chroma**
> (`pick::unsaid_chroma`): FFmpeg's 4:2:0 rows, then libvpx's at its default
> (`ROOMLERD_VP9_CHROMA`, else 4:4:4), which is what the OFF dispatcher opens. R10a read
> libvpx's default for both families, so with `cell_table` on an Intel or VA-API host lost its
> hardware VP9: R10b found and fixed it, and
> `an_unsaid_vp9_ask_on_a_qsv_or_vaapi_host_binds_its_ffmpeg_420_row_first` holds it.

> ⚠️ **`software` keeps what the hello calls software** (Dv14 reads the cell's `hw`). Dv6 calls
> FFmpeg's `vp9_vaapi` software where the build has no QSV, so under `software` a VA-API host
> keeps hardware VP9 in its binding and pre-opens it, exactly as OFF does.

> ⚠️ **"Advertised" is what the viewer reads, not what `transports` lists.**
> `every_advertised_transport_binds_under_every_preference` reads the ON hello through a port of
> the viewer's `dcCodecsFromCaps` (`viewer_dc_transports`), which
> `the_viewer_port_reads_the_viewers_own_code` pins to `ui/src/composables/videoCells.ts`. Read
> through `transports` alone it was green by construction while 12 of the 17 recorded hosts kept
> an `ffmpeg-hevc_*` name, and 4 an `ffmpeg-av1_*` one, under `software` (the #5038 review's M1).

Only the first row of a two-family binding is pre-opened: a host proving two FFmpeg VP9 rows
pre-opens the first alone, where OFF's `new_vp9` tries both (`r10b:PREOPEN-1`, R11's). The
whole part, with its RED and its cells: [rc-media-pipeline.md §15, part 2](rc-media-pipeline.md#part-2-r10b-the-datachannels-dispatcher-and-its-open-read-the-binding-5028).

## The cell resolution — from the matrix to a session

The picker offers two independent dropdowns, **codec** and **chroma format**, and
greys every cell that cannot work with the reason. A cell is offered only when the
agent proved it, the browser can decode it, and this page has not already seen it
fail. Everything the viewer knows about cells goes through ONE derivation,
`ui/src/composables/videoCells.ts` — the codec picker and the admin codec chips
read the same functions.

⚠️ **Since FR-135 R13** the picker's verdicts and connect's pick come from one rank
over these cells and one table of what the browser decodes (`rankRows`,
`ui/src/composables/videoCells.ts:785`), described in
[remote-control.md §11.23](remote-control.md#1123-one-codec-rank-over-the-devices-cells-fr-135-r13).
The diagram and the auto-rank below are the rank before it (`cellAvailability` and its
probes, `pickAutoTransport`), which R13's second PR deleted with its switch; they stay
as the record of what R13 replaced. The stored choice (#3651) below is what the one
rank reads.

A stored pick is held to the device again at connect, because the picker only greys
what a person is about to choose. A choice also becomes this browser's default for
every other device, and a per-device override outlives an agent losing a cell. The
agent answers a `preferred_transport` it does not offer by dropping to the RTP track
and telling nobody (`agents/roomlerd/src/signaling.rs:5337`), and the viewer ignores
that track while it holds a DataChannel transport
(`ui/src/views/remote/RemoteControl.vue:1408`). The session reads connected, with a
hidden `<video>` playing and a black canvas, and a healthy track keeps the stall
watchdog quiet. So the rank holds the pick to the device's cells (`pickRow`,
`ui/src/composables/videoCells.ts:895`): a pick the device lacks runs the Auto order for
that session and leaves the pick stored (#3167). H.264 keeps
its own fallback to the RTP track, which is safe only because that pick also forces
`preferredCodec: 'h264'`. HEVC, AV1 and VP9 carry no codec, so their RTP track would
take the best codec both ends list, whether or not the host can open it there.

```mermaid
flowchart TB
    subgraph agent["agent side"]
        PR[probe → video_cells + hw] --> H[rc:agent.hello]
    end
    subgraph viewer["viewer side — videoCells.ts"]
        H --> CF["cellsFromCaps()<br/>video_cells when present,<br/>else legacyCells() from the pre-FR-77 fields"]
        BD["browser decode probes<br/>WebCodecs isConfigSupported + real-bytes trials:<br/>HEVC (hw / sw / RExt) · AV1 (hw / sw)<br/>H.264 High 4:4:4 (avc1.F4…) · VP9 profile 1"] --> AV
        CF --> AV["cellAvailability(codec, chroma)<br/>→ {ok, reason, hw}"]
        BAN["page-scoped trial bans<br/>(a cell that failed once on this page)"] --> AV
        AV --> PK["picker: codec × chroma,<br/>greyed cells carry remote.codec.reason.*"]
        PK --> RC["resolveChroma(auto, priority, pairCan444)<br/>Auto ranks explicit 4:4:4 only when both ends are hardware,<br/>then H.264 4:4:4, then VP9 4:4:4 hw, then libvpx"]
    end
    subgraph session["session"]
        RC --> RQ["rc:session.request<br/>codec + chroma_pref"]
        RQ --> DP["agent dispatch<br/>names_444(codec) minus the denylist,<br/>else the 4:2:0 cascade"]
        DP --> VI["rc:video-info<br/>the chroma the pipeline really runs"]
        VI -. "a rejected 4:4:4 open is remembered<br/>as failedBefore" .-> BAN
    end
```

| Reason (`remote.codec.reason.*`) | What it means |
|---|---|
| `agentNo…` / `agentNoH264_444` … | the host's matrix has no such cell (the probe did not open it, or the denylist removed it) |
| `browserNo…` / `browserNoH264High444` … | WebCodecs cannot decode that codec string here (Chromium keeps one `HEVCPROFILE_REXT` for every RExt chroma form, so HEVC 4:4:4 is proven by real bytes, never by `isConfigSupported`) |
| `chroma420` | the codec has no 4:4:4 form on either end (AV1 everywhere) |
| `failedBefore` | this page already saw the cell fail — the page-scoped trial ban is the real proof a cell works |
| `av1NoHw444` | AV1 4:4:4 does not exist as a session cell |

Auto-rank, explicit 4:4:4 first: **HEVC 4:4:4** (hardware on both ends — NVIDIA and
Intel on Chrome ≥ 137) → **H.264 4:4:4** (NVENC `high444p`, software decode) →
**VP9 4:4:4 hardware** (QSV / VAAPI, behind the denylist) → **VP9 4:4:4 libvpx**,
the only rung *Sharper-on-Auto* upgrades to. A session never shares a pipeline
with the other chroma form of the same codec (`FfmpegDcCodec::pipeline_label`:
`HEVC-444`, `H264-444`, `VP9-444`), and `rc:video-info` reports the chroma the
pipeline really runs, so a rejected 4:4:4 open that fell back to 4:2:0 is never
mistaken for the cell that was asked for.

### The stored choice: one value per pair (#3651)

The two dropdowns are two axes, and the page stores one flat value for them, from
one list: `RC_CODEC_CHOICES` (`ui/src/composables/useRemoteControl.ts:2565`). The
type `RcCodecChoice` and the per-device allow-list both derive from it. Every pair the
picker offers has a value of its own there, so a pair keeps its chroma through
storage and a reload, except on AV1, which has one chroma in a session.
`choiceFromPicker` and `pickerFromChoice` (`ui/src/composables/videoCells.ts:184`,
`:204`) map the axes to the value and back. Their switches, and
`codecChoiceToSettings`'s, have no `default`, so a codec or a value added to its list
without a case fails the type check. The unit test asserts the round trip as a
property over `PICKER_CODECS` × `PICKER_CHROMAS`
(`ui/src/__tests__/composables/videoCells.spec.ts`).

⚠️ Until #3651, HEVC and H.264 had no 4:2:0 value. "Standard (4:2:0)" was stored as
plain `hevc` / `h264`, which follows the Priority dial: the dropdown snapped back to
"Auto (follows Priority)", and on Sharper, the default dial (`useRemoteControl.ts:3322`), a pair that can
do 4:4:4 opened in 4:4:4. A plain `hevc` / `h264` stored before still means chroma
Auto and still follows the dial.

```mermaid
flowchart LR
    PK["the two dropdowns<br/>codec × colour detail"] -->|choiceFromPicker| CH["one stored value<br/>from RC_CODEC_CHOICES"]
    CH -->|"at connect"| PD["per device<br/>roomler-rc-codec.v1:agent-id"]
    CH -->|codecChoiceToSettings| ST["three refs, also the per-browser default<br/>transport · chroma · preferred codec"]
    PD -->|"the next connect"| ST
    ST -->|settingsToCodecChoice| SH["the value shown"]
    SH -->|pickerFromChoice| PK
    ST -->|"connect: resolveChroma(chroma, dial, pairCan444)"| RQ["rc:session.request<br/>preferred_transport · chroma_pref"]
```

| Codec × colour detail | Stored value | Settings: transport · chroma (`codecChoiceToSettings`, `useRemoteControl.ts:3387`) | What the request carries |
|---|---|---|---|
| HEVC × Auto | `hevc` | `data-channel-hevc` · `auto` | `chroma_pref: yuv444` on Sharper when both ends do HEVC 4:4:4, else none (4:2:0) |
| HEVC × Standard (4:2:0) | `hevc-420` | `data-channel-hevc` · `yuv420` | no `chroma_pref` (4:2:0), whatever the dial: the request HEVC × Auto sends on Balanced |
| HEVC × Crisp text (4:4:4) | `hevc-444` | `data-channel-hevc` · `yuv444` | `chroma_pref: yuv444` when both ends do it, else none |
| H.264 × Auto | `h264` | `data-channel-h264` · `auto` | as HEVC × Auto, with H.264 High 4:4:4 (software decode here) |
| H.264 × Standard (4:2:0) | `h264-420` | `data-channel-h264` · `yuv420` | no `chroma_pref`: the 4:2:0 cell, which the browser decodes in hardware |
| H.264 × Crisp text (4:4:4) | `h264-444` | `data-channel-h264` · `yuv444` | `chroma_pref: yuv444` when both ends do it |
| VP9 × Auto / 4:2:0 / 4:4:4 | `vp9` / `vp9-420` / `vp9-444` | `data-channel-vp9-444` · `auto` / `yuv420` / `yuv444` | Auto follows the dial; an explicit chroma is sent as `chroma_pref` |
| Auto × Auto / 4:2:0 / 4:4:4 | `auto` / `auto-420` / `auto-444` | `auto` · `auto` / `yuv420` / `yuv444` | the Auto order; an explicit chroma pins it (`autoOrder`, `ui/src/composables/videoCells.ts:840`) |
| AV1 × any | `av1` | `data-channel-av1` · `auto` | none: AV1 has one chroma in a session |

With the legacy H.264 mapping (`roomler-rc-h264-rtp=1`, `useRemoteControl.ts:3101`), `h264` and
`h264-420` take the RTP track and `<video>` (`webrtc` · `auto` / `yuv420`). That track
is 4:2:0 only, so both send the same request. `h264-444` ignores the flag, because the
RTP track cannot carry 4:4:4.

A choice that cannot run on the device keeps its chroma through the fallback:
`hevc-420` on a device without HEVC runs the Auto order at 4:2:0 (`pickRow`,
`ui/src/composables/videoCells.ts:895`), and so does HEVC that this browser cannot
decode smoothly in hardware, with a caption that says why; H.264 without its data
channel takes the RTP track.

Two stores hold the choice:

| Store | What it holds | Written | Read |
|---|---|---|---|
| per device | `roomler-rc-codec.v1:<agent id>` = the value | at connect, for a pick made on this page (`codecConnectAction`, `useRemoteControl.ts:2612`; `persistCodecChoice`, `:2596`) | at connect, through the persist-free apply path (`readStoredCodecChoice`, `:2584`; `applyCodecChoiceSettings`, `:7960`); a value not in the list reads as no override |
| per browser, the default of a device with no override of its own | the settings, in three keys: `roomler-rc-video-transport.v2`, `roomler-rc-vp9-chroma`, `roomler-rc-preferred-codec` (a fourth, `roomler-rc-render-path`, went with FR-135 R13's second PR) | by the picker's setter (`codecChoice`, `useRemoteControl.ts:7933`) | at page load: the dropdowns show `settingsToCodecChoice(transport, chroma)` (`:3463`), which reads an explicit chroma back on every transport that can carry it |

The transport key's reader, `readStoredVideoTransport`
(`ui/src/composables/useRemoteControl.ts:3199`), checks the stored value against the one
list of transports, `RC_VIDEO_TRANSPORTS` (`ui/src/composables/useRemoteControl.ts:3156`).
The type `RcVideoTransport` derives from that list, as `RcCodecChoice` derives from
`RC_CODEC_CHOICES`, so a transport added to the list is read back after a reload with
no second edit. A value not in the list, or a page whose storage the browser refuses,
reads as `auto`. The unit test round-trips every transport, and every choice with and
without the H.264 RTP mapping, through a reload
(`ui/src/__tests__/composables/useRemoteControl.videoTransport.spec.ts`).

⚠️ **Until #4101 the reader dropped `data-channel-h264`.** It kept a hand-kept copy of
the list, and every H.264 per-browser default (`h264`, `h264-444`, `h264-420`) read back
as transport `auto` on a device with no override of its own: the chroma, a key of its
own, survived, and the codec did not. #4101 stores nothing new. A stored
`data-channel-h264` is the value every H.264 pick has written, and it now reads as
itself, so after the upgrade such a device opens on H.264 instead of the auto rank. The
key stays `roomler-rc-video-transport.v2` (`ui/src/composables/useRemoteControl.ts:3170`),
because a new key would reset every stored pick.

A page from before #3651 that reads what a newer page stored (a tab in a session does
not reload, and a roll can go back) stays safe. The per-device `hevc-420` / `h264-420`
read as no override there and stay stored. The per-browser keys hold only values that
page knows: `hevc-420` shows as HEVC × Auto and still asks for 4:2:0, because that
page's connect reads the chroma key directly, as connect's explicit HEVC and H.264 arms
did until FR-135 R13's second PR deleted them, and `h264-420` shows as Auto × Standard
(4:2:0) and runs the auto rank at 4:2:0. A page
from before #4101 still reads a stored `data-channel-h264` as `auto`, as it always did.

## The probe lifecycle

A capability probe is untrusted third-party code by definition — vendor drivers
and, through them, GPU firmware — so it does not run in the daemon's address
space. `encode::caps::detect()` (`agents/roomlerd/src/encode/caps.rs`) answers
from the cache when it can, and otherwise spawns `roomlerd caps-probe` two or
three times, more if a `base` child dies:

```mermaid
flowchart TD
    S([daemon start]) --> K{cache key?<br/>build × hardware × knobs}
    K -- "macOS: no fingerprint<br/>ROOMLERD_CAPS_CACHE=0" --> B
    K --> L{caps-cache.json<br/>same key, < 7 days?}
    L -- hit --> M[merge: driver-derived fields from the cache,<br/>permissions / verbs recomputed now<br/>probe_cached = true; the proven<br/>GPU-input forms and learned denies installed]
    L -- "miss (reason logged)" --> B["child 1 — ROOMLERD_CAPS_PHASE=base<br/>every 4:2:0 cell, the software cells,<br/>the vp9_qsv IDR verdict"]
    B -- "died / hung, no report" --> R{"run_base: at most 9 runs,<br/>none started after 90 s"}
    R -- "same cell twice, or a hang:<br/>denied, and run again" --> B
    R -- "first death in a cell,<br/>or none to blame: run again" --> B
    R -- "out of runs or time,<br/>or two deaths with no cell" --> SW["one more child — PHASE=software<br/>libvpx's cell alone: it needs no driver"]
    SW -- "ROOMLER_CAPS_JSON: no hardware,<br/>and what was learned still holds" --> C
    SW -- "died / hung" --> F[driver-free caps,<br/>no hardware advertised]
    B -- ROOMLER_CAPS_JSON --> C{candidates_444:<br/>hardware NVENC / QSV / VAAPI cells<br/>on the 4:4:4-capable list, minus the denylist}
    C -- none --> P
    C -- some --> T["child 2 — PHASE=444<br/>ROOMLERD_CAPS_444_NAMES=…<br/>announces each open on stdout first"]
    T -- ROOMLER_CAPS_444 --> G[merge_444: the named cells gain yuv444;<br/>hevc_chroma follows the legacy rule]
    T -- "died / hung" --> H2["the 4:2:0 matrix, and the log names<br/>the last open — the entry for encoder_cells_deny"]
    G --> P
    H2 --> P
    P{candidates_gpu:<br/>zero_copy on, or unset and the cell listed?<br/>the QSV, NVENC and VideoToolbox<br/>4:2:0 cells the GPU input covers,<br/>minus both denylists}
    P -- "none: the switch is off, unset with no cell listed,<br/>or no such cell" --> W
    P -- some --> U["child 3 — PHASE=gpu<br/>ROOMLERD_CAPS_GPU_NAMES=…<br/>each GPU-input form opened on a device of its<br/>frames' adapter, two GPU frames encoded<br/>(VideoToolbox: IOSurface frames until a packet)"]
    U -- ROOMLER_CAPS_GPU --> V[gpu_input: the forms<br/>a session may open]
    U -- "died / hung" --> V2["no GPU-input form, and the log names<br/>the last open — the entry for zero_copy_deny"]
    V --> W{any hardware cell, and no cell<br/>denied on a hang or a kill only?}
    V2 --> W
    W -- yes --> ST[store caps-cache.json atomically,<br/>with the confirmed learned denies]
    W -- no --> N[not cached: a boot-time driver race<br/>or a transient must not be frozen]
    ST --> H([hello: video_cells, probe_ms, probe_cached])
    N --> H
    M --> H
    F --> H
```

| Outcome of a child | Verdict |
|---|---|
| non-zero exit, or killed by a signal | phase base: it costs the cell it died in, not the host ([below](#a-dead-child-costs-the-cell-it-died-in)), and no hardware only when there is no cell to blame (logged at ERROR with the status) · phase 444: the 4:2:0 matrix, the last announced open named · phase gpu: every cell as before, no GPU-input form, the last announced open named |
| still running after 60 s | told to die, and the probe goes on within 10 s whether it went or not ([below](#a-dead-child-costs-the-cell-it-died-in)); as above, except that phase base does not confirm a hang with a second one |
| could not spawn | no answer from that phase, no retry |
| clean exit with no marked line | inside an open: as a non-zero exit (a driver that called `exit(0)`) · otherwise no answer from that phase, no retry |
| a marked line, however the child ended after it | that phase's answer, as reported: every open behind it had come back (a learning-off run needs a clean exit) |

Why two children (P3c): on the 0.4.84 roll CORPLAP-3's Intel media runtime died
with `0xc0000005` on the first `vp9_qsv` 4:4:4 open over VUYX, and with ONE child
that cost the daemon every hardware cell — `av1_qsv`, `h264_qsv`, `vp9_qsv` 4:2:0
gone for a cell no session needed. A faulting 4:4:4 open now costs only the
4:4:4 forms. The second child announces every open on stdout first
(`ROOMLER_CAPS_PROGRESS:`, line-buffered so it survives the crash) because on a
service host its stderr reaches no log.

Why a third (FR-118 P2-3): a QSV encoder that takes GPU frames
(`zero_copy`, [FR-118](fr/FR-118-gpu-resident-frames.md) §5.4) opens on a frame
pool of the capture's own D3D11 device, an open no other cell makes. The `gpu`
child makes it first and encodes two GPU frames through it. QSV's forms open
on a device of the adapter the SystemContext DXGI arm captures on, and NVENC's
(FR-118 P3) on a device of the NVIDIA adapter, where WGC's device goes.
VideoToolbox's (FR-118 P5) needs no device: the child feeds it IOSurfaces it
makes itself until a packet comes out. A
session opens that form only for an encoder the child proved
(`input_reason=unproven` otherwise), so a driver that faults on it takes down a
child, never the daemon. With `zero_copy` off, or unset while the default list
names none of the host's cells (FR-132 P2, [below](#the-default-list-fr-132-p2):
the list ships empty), there are no candidates and no third child. The proven names (`gpu_input`) ride the cache with the caps; they
are not a wire capability.

Why a cache (P3a): the matrix probe costs 4–6 s on a Windows host with two GPUs,
paid on every daemon start for an answer that changes only when the GPU, its
driver, the OS build or the roomlerd build changes. The key:

| Key part | What it is | Why |
|---|---|---|
| **build** | crate version + the executable's length and mtime | a dev build with the same version number is a different build |
| **hardware** (`encode/hwid.rs`) | Windows: every display-class driver instance's `DriverDesc` / `DriverVersion` / `MatchingDeviceId` from the registry + the OS build and UBR. Linux: sysfs DRM ids + kernel driver per card, the NVIDIA module version, the kernel release, size + mtime of the userspace driver libraries the backends dlopen. macOS: none | NVENC, the Intel media runtime and AMF all ship inside the display driver; Media Foundation's codec set is the OS build's. macOS's probe is ~100 ms and VideoToolbox is the OS — no key, no cache |
| **knobs** | SHA-256 of every `ROOMLERD_*` knob (env + the config fallbacks the child receives) | a denylist edit or `ROOMLERD_DC_H264=0` changes the answer; hashed because an env block can carry a token |

Rules that are load-bearing: only a result with a **hardware** cell is cached (a
no-hardware answer is the cheap case, and the one a service starting before the
display driver produces); a hit takes **only** the driver-derived fields
(`hw_encoders`, `codecs`, `transports`, `hevc_chroma`, `vp9_chroma`,
`video_cells`, the vp9_qsv IDR verdict) and recomputes permissions, the
GUI-session state and every verb list; the hello then says `probe_cached: true`
with `probe_ms` = the cached probe's duration. Every miss logs its reason. A
confirmed learned deny rides the file with the caps, and a hit installs it, so
a session stays out of what the matrix leaves out. On a Windows service host the
WORKER (console session) runs the probe and owns the cache file. Measured: a hit
answers 0.5 s after `agent starting` where the probe took 3.6 s.

⚠️ **The knob half of the key makes every `ROOMLERD_*` variable a probe
trigger, including ones that have nothing to do with encoding.** Flipping a
capture flag (`ROOMLERD_PORTAL_CAPTURE`, `ROOMLERD_VIRTUAL_DESKTOP`, …) misses
the single-entry cache (`a ROOMLERD_* knob changed`) and the next start runs
the full probe — and restoring the old value is a *second* miss. Measured on
the WSL2 dev host (2026-09-25, FR-45 AC2): a fresh NVENC probe **hung** while a
software-rendering compositor rig loaded the box — `caps probe: the probe child
hung` after the 60 s bound, `env -i roomlerd caps` reproducing a 75 s stall
where the same command from a login shell took ~5 s — and the pumps then
missed the watchdog's 90 s window, so the daemon forced `exit(2)` and systemd
restarted it into the same probe. With the load stopped the identical probe
took 4.6 s. So: change knobs on an **unloaded** host, wait for `rc:agent.hello
sent`, and only then load it; tear the load down before restoring them. The
sequence is written out in [`linux-capture.md` §7](linux-capture.md#7-configuration).

Implementation notes that keep the child honest:

- The child sets `ROOMLERD_CAPS_CHILD=1`; `detect()` seeing it computes
  in-process, so nothing can recurse into an endless spawn.
- stdout is **marker-parsed, not last-line-parsed** — the daemon logs to stdout,
  so "the last line" would have been a log line on the very first run.
- The child **never `println!`s** (#2719). Every line goes through
  `child::emit`, which writes and flushes without panicking. On an update the
  supervisor terminates the worker while its probe child still runs, so the
  child's report meets a pipe whose reader is gone (`os error 232` on Windows,
  EPIPE elsewhere). `println!` panicked there, and the panic hook filed an agent
  crash on every update a stop met a probe. A closed pipe now means "the parent
  is gone": the child exits `3` (`EXIT_PARENT_GONE`) and records nothing.
- The child **ends with the worker** (#2717). On Windows it joins a
  `KILL_ON_JOB_CLOSE` job that the parent holds while it waits
  (`child::tie_to_this_process`). A worker can die mid-probe: terminated by its
  service host, crashed, or leaving at its 3 s runtime-shutdown budget without
  waiting the probe out (#2718). Untied, it would leave an orphaned
  `roomlerd.exe caps-probe` holding the binary an update is replacing, and a
  child hung in a driver would run on with nobody enforcing the 60 s bound.
  Under systemd, the unit's control-group stop already reaches the child.
- The child's **stderr is inherited on purpose**: its per-codec probe lines are
  the record of *which* codec died, and they belong in the daemon log directly
  above the verdict.
- The child does not inherit the config-fallback registry, so `child::probe()`
  exports every registered knob as a real `ROOMLERD_*` variable (precedence
  preserved), and the parent recomputes `caps.rpc` — a verb derived from CONFIG
  belongs to the parent, never the probe.
- The child prints a `ProbeReport` envelope (`{caps, vp9_qsv_idr}`); the
  vp9_qsv runtime-IDR verdict lived in the child from rc.433 to 0.4.84 and never
  reached a session.
- `ROOMLERD_HW_AUTO=0` and `ROOMLERD_ENCODER=software` do **not** skip the probe.
  Those select an encoder; the probe enumerates what to *advertise*.

### The `gpu-cross` phase: one frame across two adapters (FR-135 R17)

On a host where one adapter drives the panel and NVENC sits on another (neo16: a Radeon
owns the panel, an RTX 5090 encodes), a SYSTEM session's GPU frames are on the panel's
adapter. NVENC refuses them there (`input_reason=adapter_mismatch`), and the session falls to
the CPU path. R17 copies the frame across with D3D12
([FR-135 §6.3](fr/FR-135-one-rc-media-pipeline.md#system-on-an-amd-panel--nvidia-the-cross-adapter-copy-d5--b)).
Its PR 1 builds the proof and nothing a session sends: a fourth child phase, `gpu-cross`,
which proves two forms on ONE frame the duplication hands out (the first in 5 s that can
tell a copy, #4921), each compared byte for byte with D3D11's `CopyResource` and `Map` of it.

| Form | Proven when |
|---|---|
| `copy_readback` | the panel adapter's COPY queue reads the frame back to a READBACK buffer unchanged |
| `cross_adapter:<cell>`, one per NVENC cell | the frame crosses a cross-adapter heap to a landing texture on the NVIDIA adapter unchanged, and that cell takes landed frames as its GPU input and encodes two |

The cells are those whose GPU-input form the `gpu` phase proved
(`proven_nvenc`, `agents/roomlerd/src/encode/ffmpeg/gpu_input.rs:513`), because the
route hands an encoder GPU frames. That phase proves a cell only where `zero_copy` admits it,
and FR-132's default list ships empty, so on a host with the switch unset the child carries
the frame to no cell and proves `copy_readback` alone. The state then reads `proven` with no
`cross_adapter` entry, and the first session after a cell is proven asks again. The frame
stays in the child's memory, is compared there, and is never stored or sent.

```mermaid
sequenceDiagram
    participant S as consented session (SYSTEM worker)
    participant T as trigger thread
    participant C as gpu-cross child
    participant F as gpu-cross.json
    S->>T: cross_adapter or copy_readback on, no legacy entry for either
    Note over S: the session goes on, it never waits
    loop once a second, until Default (a wait is not a try)
        T->>T: WTS lock state, then the input desktop's name
        T-->>S: gpu_cross = waiting:desktop:..., once a reason
    end
    loop on Default, up to 10 reads of the key, a second apart
        T-->>S: gpu_cross = waiting:pair:..., once a reason
    end
    Note over T: no key after the tenth read: could_not_try:pair:..., no child, nothing counted
    loop while another session's child runs
        T-->>S: gpu_cross = waiting:child:another session's child is running
    end
    T->>F: the key for this boot: needs a run?
    alt the verdict holds
        T->>S: rc:media-plan gpu_cross = cached:...
    else no verdict under this key
        T->>S: gpu_cross = running
        T->>C: caps-probe, ROOMLERD_CAPS_PHASE=gpu-cross
        C->>C: desktop, pair, duplicate, reference, readback, carry, encode:cell
        C-->>T: ROOMLER_CAPS_CROSS: lines, then done
        T->>F: fold, written atomically
        T->>S: gpu_cross = proven, refused:..., could_not_try:..., killed
    end
    opt the session ends first
        S->>T: the session's end
        T->>C: killed: stopped, nothing cached, nothing counted
    end
```

**The child's steps** (`prove`, `agents/roomlerd/src/system_context/gpu_cross.rs:188`). Each
is announced as `ROOMLER_CAPS_PROGRESS:gpu-cross:<step>` before it runs, so a death names it.

| Step | What | A failure |
|---|---|---|
| (before) | binds `WinSta0` and the input desktop, which must be `Default`; enumerates the adapters | `could_not_try:desktop:…`, never counted, when the desktop is not `Default`, or refuses a process that is not SYSTEM; `could_not_try:bind:…`, counted, when the bind failed any other way (`Unbound::could_not_try`, `agents/roomlerd/src/encode/gpu_cross.rs:285`); `could_not_try:pair:…` |
| `duplicate` | a D3D11 device on the panel's adapter (the DXGI-direct arm's rule, `find_primary_output`), `DuplicateOutput`, and a first BGRA8 frame within 5 s | `could_not_try:duplicate:<HRESULT> (<call>)` before the first frame; `could_not_try:duplicate:no frame in 5 s` when none came |
| `reference` | from the first frame on, within the same 5 s, frames until one can tell a copy (#4921, `pick`, `agents/roomlerd/src/encode/gpu_cross/pick.rs:192`). The frame kept, read with D3D11's copy and `Map`, must hold two colours: a frame of one reads the same whether a copy moved its rows or, on a black frame, never ran (`tells_a_copy`, `agents/roomlerd/src/encode/gpu_cross.rs:315`). The first frame is read whatever its `DXGI_OUTDUPL_FRAME_INFO` says, as the session's capture reads it: a duplication's first acquire can say `LastPresentTime` 0 and still carry the image. A later frame whose `LastPresentTime` and `AccumulatedFrames` are both 0 (only the pointer moved) goes back unread. A frame of one colour goes back, and the next is taken 100 ms later (`READ_GAP`), so the readbacks beside the live session stay at ten a second at most. The child says the frames it took as its `frames` line, which the trigger's `gpu-cross: the proof ran` log line carries (`frames=…`) | `could_not_try:reference:no frame in 5 s could tell a copy: <n> seen, <n> pointer-only, <n> uniform; last: LastPresentTime=0, AccumulatedFrames=0`, which a still desktop of one colour (a blank lock screen) reads too; `could_not_try:reference:<HRESULT> (D3D11's readback)`; `could_not_try:reference:<HRESULT> (AcquireNextFrame)` when the duplication is lost after its first frame (a lock, a UAC prompt, a mode change), with a `frames` line that says how many came first |
| `readback` | `copy_readback`: the panel's COPY queue waits on the D3D11 context's fence, copies to a READBACK buffer, and the rows are compared without their padding | `copy_readback` refused, naming the D3D12 step (`panel_device`, `surface_open`, `fence_late`, `bytes`, …) |
| `carry` | the panel's COPY queue copies the frame into a buffer in a cross-adapter heap and signals a shared cross-adapter fence; the frame goes back to the duplication once the CPU sees it; the NVIDIA adapter's COPY queue copies the buffer into a landing texture (`carry`, `agents/roomlerd/src/system_context/gpu_cross.rs:859`) | every cell's `cross_adapter` refused, naming the step. After the readback's `fence` or `fence_late` it does not run, and every cell takes the readback's refusal (below) |
| `encode:<cell>` | that cell, opened on the landing texture's device with its GPU input at even sides, an odd side less one (NVENC's GPU input refuses an odd side; the encoder reads the frame's top left), encodes two landed frames to something (`feed`, `agents/roomlerd/src/system_context/gpu_cross.rs:955`) | that cell's `cross_adapter` refused |

**`carry` is the session's route** (R17 PR 3): the same `d3d12::Route` and `Landed::land`, a
landing texture from a pool made by the session's `landing_maker` on the device the `gpu`
phase proved NVENC on, and that device's `released` signal at the take (`carry`,
`agents/roomlerd/src/system_context/gpu_cross.rs:859`). So the proof covers the code a session's
frames take ([remote-control.md](remote-control.md#the-system-arms-route-across-adapters-fr-135-r17)).

**A copy that may still run is kept until the child exits.** After a fence refused or late
(`fence`, `fence_late`), the readback's copy or `carry`'s may still run on the GPU, and D3D12
leaves the lifetime of what a copy uses to the application: freed under a running copy, it can
fault the device. So the child keeps those objects until it exits, a deliberate leak in a
process about to end (`keep_until_exit`, `agents/roomlerd/src/system_context/gpu_cross.rs:336`),
and nothing more goes on that device: after the readback's, `carry` does not run, and each cell
takes that refusal (`carry_after`, `agents/roomlerd/src/system_context/gpu_cross.rs:324`).
Whether the copy was submitted is the refusal's own bit (`Refusal::in_flight`,
`agents/roomlerd/src/system_context/d3d12.rs:201`): `fence_late`, or a `fence` at `done`'s signal
or its wait, skips `carry`; a `fence` refused before the submission (the D3D11 signal, the queue's
wait on it) leaves the device idle, and `carry` runs, as after any other refusal.

**D3D12 is resolved at run time.** `d3d12.dll` is loaded by name from System32 only
(`LOAD_LIBRARY_SEARCH_SYSTEM32`), the first time a device is asked for
(`load_runtime`, `agents/roomlerd/src/system_context/d3d12.rs:245`), so the import
table gains no `d3d12.dll` and a copy planted beside the binary is never the one loaded. The
child loads it, and so does a SYSTEM worker whose session has `copy_readback` on and proven
for the panel's adapter, at the first native frame its readback reads (`Path::build`,
`agents/roomlerd/src/system_context/copy_readback.rs:549`,
[remote-control.md](remote-control.md#the-system-arms-readback-through-the-copy-queue-fr-135-r17)).
So does one whose session `cross_adapter` claims, at the first frame its route carries once
proven (`made_for`, `agents/roomlerd/src/system_context/cross_adapter.rs:631`,
[remote-control.md](remote-control.md#the-system-arms-route-across-adapters-fr-135-r17)).
The worker reads the key through DXGI alone, so a session with neither switch on, or without
its proof, never loads it, and the daemon never does.

**The key** (`CrossKey`, `agents/roomlerd/src/encode/gpu_cross.rs:222`). Stable ids only, never a
LUID: Windows assigns those at each boot.

| Key part | What it is | Why |
|---|---|---|
| **pair** | the PCI vendor, device and subsystem ids and the user-mode driver's version (`a.b.c.d`) of the adapter that owns the panel, and of the first NVIDIA adapter when that is another (`pair_at`, `agents/roomlerd/src/encode/gpu_cross.rs:199`) | the proof is about those two drivers; a reboot that moves every LUID keeps the verdict, and a driver update asks again |
| **build** | `caps-cache.json`'s: the crate version and the executable's length and mtime | the D3D12 calls, FFmpeg and NVENC's open ship in the binary |
| **os** | `CurrentBuildNumber.UBR` | DXGI and the D3D12 runtime ship with Windows |

Unlike `caps-cache.json`'s key it holds neither the knobs nor an age: a proof does not lapse
with time, and the switches that pick a session's form are read by the session. The file is
`gpu-cross.json`, beside `caps-cache.json`, written atomically (a temporary file, then a
rename), so two workers that overlap at a session switch cannot tear it.

**What a run leaves** (`fold`, `agents/roomlerd/src/encode/gpu_cross.rs:642`):

| The child | Cached under the key |
|---|---|
| ran to its end | every form it printed; a form it left out is refused |
| died of a fault (`is_fault`'s list, the planted fault's `0xC0000409` included), or ran out of time (`Hung`, a cut-off pipe, one that would not die) | the forms it printed; every other form refused at the step it was in: `fault (<status>) at carry`, `timeout at readback` |
| could not try (a desktop it could not bind, no hardware adapter owns the panel, another pair than the key's, no duplication, no frame, not BGRA8, no frame in 5 s that could tell a copy) | a count: the third caches `could_not_try:<step>:<why>` until the key changes (`COULD_NOT_TRY_BEFORE_CACHED`, `agents/roomlerd/src/encode/gpu_cross.rs:111`) |
| could not try because the input desktop is not `Default`, or refuses a process that is not SYSTEM | nothing, and no count: a wait is not a try |
| was never started, because the worker found no pair in ten reads of the key (the session shows `could_not_try:pair:<why>`) | nothing, and no count: there is no key to count under |
| died any other way (an EDR's terminate, an OOM kill) | a count: the third caches every form it left `refused: killed` |
| was killed by us because its session ended first | nothing, and no count (`stopped`) |
| never started | nothing, and no count |
| would not die when killed | as a timeout above. At its hang it takes nothing from Media Foundation, unlike a first probe's child: it ran beside a live session, and no session waits on it. It still counts as stuck (`stuck_children`) until it dies, as every probe child does, so no `gpu-cross` child starts while one is, and a [#3280 ladder](#a-host-that-ran-out-of-time-gets-another-try) that is climbing reads it as it reads any stuck child: it waits, and once no session is live it holds Media Foundation back |

The two counts are kept apart, a key change sets both back to 0, and so does a decided
verdict. Without them a host whose duplication never opens, or whose EDR kills the child,
would start a child at every consented session, the pattern such products escalate on.

**When it runs** (D19 = C, `trigger::run`, `agents/roomlerd/src/encode/gpu_cross/trigger.rs:134`).
In the SYSTEM worker, at a consented session's start
(`agents/roomlerd/src/peer.rs:1705`, right after the session's
`rc:media-plan` starts), and only:

- when the session's `cross_adapter` or `copy_readback` is on, from the device's
  `rc_media_canary`, and a pushed `rc_media_legacy` names neither
  (`wanted`, `agents/roomlerd/src/encode/gpu_cross/trigger.rs:51`);
- on a thread of its own, which the session never waits for;
- on `Default`. Once a second it reads the console's lock as every part of the agent reads it
  (`lock_state::console_lock`, FR-164: the session the device shows, its own state through WTS first,
  the input desktop's name only where WTS cannot answer), then the input desktop's name
  (`OpenInputDesktop` with `GENERIC_READ`, then its name and `CloseDesktop`, nothing bound), and
  waits while either says otherwise or neither can read the lock (`console_on_default`,
  `agents/roomlerd/src/system_context/gpu_cross.rs:451`).
  WTS is there because, until the session's capture attaches the worker to `WinSta0`, the
  worker's own station is the service's, whose `Default` reads unlocked whatever the console
  shows (`lock_state.rs`, FR-34 P3b). While it waits the session shows
  `waiting:desktop:<why>`, once, and again only when the reason changes. If the session ends
  while it waits, nothing happens;
- there, it reads the key up to ten times, a second apart (`KEY_TRIES`,
  `agents/roomlerd/src/encode/gpu_cross/trigger.rs:82`), and shows
  `waiting:pair:<why>` while a read fails. That comes before the claim, so a session whose
  adapters do not read holds no other back. The read that finds them is logged with its try
  (`gpu-cross: the key read`). After the tenth failure the session shows
  `could_not_try:pair:<why>` and runs no child, and nothing is counted: there is no key to count
  under;
- one child at a time per worker process. A session that starts during another's run waits for
  it (`waiting:child:another session's child is running`), then reads the verdict it left. Two
  workers that overlap at a session switch can each run one, and the file's atomic write keeps
  it whole;
- only when no verdict holds for this boot's key (`needs_run`, `agents/roomlerd/src/encode/gpu_cross.rs:765`):
  none yet, another key, a stand-in's, or an NVENC cell the `gpu` phase has proven since.
  One child at most per session.

The child is the probe's own: the same signed binary as `caps-probe`, under the SYSTEM
worker's token, in the console session, with a first probe's bounds (60 s, then 10 s to die)
and the job tie, through the same spawn and wait as every phase
(`child_command`, `agents/roomlerd/src/encode/caps.rs:1514`). The cells it is handed go
through the learned deny list first, and the spawn hands the child that list, as every process
that opens encoders must read it (`cells_to_prove`,
`agents/roomlerd/src/encode/gpu_cross.rs:340`). What the session
shows is in [remote-control.md §5.1h](remote-control.md#the-cross-adapter-proof-fr-135-r17).

**The planted fault and the diagnostic.** `roomlerd gpu-cross-smoke` runs the parent's real
path by hand (`smoke`, `agents/roomlerd/src/encode/caps/cross.rs:221`): the same spawn,
bounds, job tie and fold, and it prints the key, the child's lines, the fold and the file it
would write.

| Flag | Default | What |
|---|---|---|
| `--source` | `duplicate` | `stand-in` proves on a texture of the child's own, shared as the duplication's is: the pipeline, never a verdict (a stand-in's file reads as none) |
| `--fault <step>` | none | the child aborts as it starts that step: `0xC0000409` on Windows, a fault by `is_fault`'s list. The child's inputs travel as ONE variable, `ROOMLERD_CAPS_CROSS_INPUT` (JSON: the cells, the source, the fault), which the parent builds from the cells and these flags, and the child reads once. Every spawn removes the one it inherits, and the daemon's trigger builds it with no fault and no source, so a service whose environment carries one plants nothing |
| `--cells` | `av1_nvenc,h264_nvenc,hevc_nvenc` | the NVENC cells to carry the frame to, or `none`. The child reads `zero_copy` from its environment alone here, not from the device's config (below), so without `ROOMLERD_ZERO_COPY=1` in the diagnostic's environment each cell opens on CPU frames and is refused (`it opened on CPU frames (default_off)`), a cell a session never carries to (above); with it, the run proves the form |
| `--write <path>` | nothing written | where to write the verdict file; never the daemon's own directory, which only a session writes: the folder of its `gpu-cross.json`, or the service's data root, `roomler` below the machine's `ProgramData` as `appdirs` names it, never a variable. On Windows, with FR-145's switch on (it is on unless `ROOMLERD_MACHINE_TREE_HELD`, or `ROOMLER_NODE_MACHINE_TREE_HELD` where the first is not set, holds `0`, `false`, `no` or `off`, in any case: [the kill switch](fr/FR-145-machine-tree-by-handle.md#the-kill-switch)), a path under `ProgramData` is refused too: a file there is written only through a hold of the process, and the diagnostic takes none |

**`zero_copy` when the diagnostic runs by hand.** Set `ROOMLERD_ZERO_COPY=1` in the
diagnostic's own environment to prove a `cross_adapter` form, even on a device whose config
turns `zero_copy` on. The diagnostic loads no config (its dispatch,
`agents/roomlerd/src/app.rs:2469-2479`), unlike `encoder-smoke`, `capture-smoke` and
`input-smoke`, which publish the device's config-backed knobs first (`publish_config_for_smoke`,
`agents/roomlerd/src/app.rs:7730`). A child gets the config's switches only from the fallbacks
its parent registered (`config_fallbacks_for_child`, `crates/tunnel-core/src/env.rs:70-77`), so
this child gets none and reads only the environment it inherits from the diagnostic. Without the
variable, `zero_copy` reads as unset and no cell is listed (`zero_copy_admits`,
`agents/roomlerd/src/capture/mod.rs:216-223`; `DEFAULT_CELLS` is empty, `:174`), so every
`cross_adapter` form is refused as `default_off`, while `copy_readback` still proves.

The service's own runs are not affected. Its SYSTEM worker starts as `run`
(`agents/roomlerd/src/win_service/mod.rs:719-725`), which registers its config's fallbacks at
start (`agents/roomlerd/src/app.rs:4655-4663`), and the session-start trigger spawns its child
through the same `child_command`, which hands them on as `ROOMLERD_*` variables, an operator's
variable still winning (`agents/roomlerd/src/encode/caps.rs:1525`). Read on neo16 on 0.4.244:
without the variable the diagnostic refused all three `cross_adapter` forms as `default_off` and
proved `copy_readback`; with it, every form proved, as the service's own run had (#4812).

### The `gpu-shared` phase: a cell's GPU input on a second device (FR-167 R5)

A QSV cell's GPU input is a frame pool derived from the capture's own D3D11 device
(`QsvGpuInput::open`, `agents/roomlerd/src/encode/ffmpeg/gpu_input.rs:335`). A capture rebuild
(a lock edge, a desktop switch, `ACCESS_LOST`) makes a new device, and the encoder reopens on it
(`follow_capture_device`, `agents/roomlerd/src/encode/ffmpeg/encoder.rs:3130`), which blocks for
0.6-0.9 s on Iris Xe. R5 gives the encoder a device of its own
([FR-135 §6.3](fr/FR-135-one-rc-media-pipeline.md#63-zero-copy-on-each-os-and-backend),
[FR-167 §3.1](fr/FR-167-rc-media-pipeline-finished.md#31-the-phases-fr-135-did-not-build)). The capture writes on its device A, the encoder reads on a device B made by A's adapter
LUID, and each frame crosses between them in a keyed-mutex texture shared by NT handle
(`SharedSlots`, `agents/roomlerd/src/capture/gpu_shared.rs:279`). A rebuild of A on the same
adapter leaves B, and the encoder, where they are.

A form no child has opened never opens in the daemon. So R5's PR 1 (#5000) built a child phase of
its own, `gpu-shared`, the process's one proof it leaves, and the gate an encoder meets on a
device B. R5's PR 2 (#5010) builds the session's form on the SYSTEM worker's DXGI-direct arm:
[the claim, the hand-off and its counters](#the-sessions-form-pr-2-fr-167-d29), below.
`zero_copy_shared` is built and off (`media_paths.rs`): a device's `rc_media_canary` turns it on,
and `rc_media_legacy=zero_copy_shared` beats a canary. Its first flip's shape is
`rc_media_canary=capture_wait,zero_copy_shared` on an Intel canary. `roomlerd gpu-shared-smoke`
(below) runs the child by hand.

**When it runs**, R5's own design under FR-167's D23, taken on 2026-12-15. Not at the daemon's start
and not in the probe: D23 keeps a media path's one read site at a session's open, so a push may
turn the path on, and a fault comes after the device has connected and can take its next push.
So the first session whose paths say `zero_copy_shared` asks (`ensure`,
`agents/roomlerd/src/encode/caps/shared.rs:259`), at its capture's open, with the QSV cells among
the panel vendor's cells whose GPU-input form the `gpu` phase proved. Then:

- **once per process.** The first ask with a cell starts the child; every later ask reads the
  proof as it stands and starts nothing (`ensure_with`, `agents/roomlerd/src/encode/caps/shared.rs:283`). The proof lives in the process
  (`PROOF`, `agents/roomlerd/src/encode/caps/shared.rs:215`): no file, no key, no cache. A verdict file that outlives the process is left
  for later;
- **on a thread of its own** (`gpu-shared-proof`), never the runtime's blocking pool, whose
  shutdown waits on its tasks. The session that asked never waits on it, and stays on one device;
  the sessions after the answer take device B for the cells it proved;
- **as every probe child runs**: the same signed binary in child mode (`caps-probe` with
  `ROOMLERD_CAPS_PHASE=gpu-shared`), a first probe's bounds (60 s, then 10 s to die), the job
  tie, and the same spawn and wait (`run`, `agents/roomlerd/src/encode/caps/shared.rs:333`; `child_command`,
  `agents/roomlerd/src/encode/caps.rs:1514`). Not while a probe child is stuck in a driver
  (`stuck_children`), and it takes nothing from Media Foundation at a hang, since no first probe
  waits on it (`try_for`, `agents/roomlerd/src/encode/caps/shared.rs:367`);
- **final for the process.** A crash, a kill or a timeout fails the proof; it is logged once,
  plainly (`settle`, `agents/roomlerd/src/encode/caps/shared.rs:316`), and never retried, nor the child started again, until the next
  start. A panic on the proof's thread settles it `failed` too, never `running` for good
  (`SettleOnUnwind`, `agents/roomlerd/src/encode/caps/shared.rs:266`): the release build unwinds.

```mermaid
sequenceDiagram
    participant S as first session with zero_copy_shared
    participant P as the process's proof
    participant T as gpu-shared-proof thread
    participant C as gpu-shared child
    participant E as a later encoder on device B
    S->>P: ensure(the cells the gpu phase proved)
    P-->>S: running: the session stays on one device, never waits
    P->>T: the first ask with a cell, once per process
    T->>C: caps-probe, ROOMLERD_CAPS_PHASE=gpu-shared
    C->>C: devices, slots, open:cell, handoff:cell, teardown
    C-->>T: ROOMLER_CAPS_GPU_SHARED: proven, refused, setup, then exit 0
    T->>P: answered, or failed: logged once
    E->>P: gpu_input::plan on a marked device: admits(cell)?
    P-->>E: a proven cell opens on B, any other takes CPU frames (unproven)
```

**The child's steps** (`prove`, `agents/roomlerd/src/encode/caps/shared.rs:511`). Each is
announced as `ROOMLER_CAPS_PROGRESS:gpu-shared:<step>` before it runs, and ended with
`ROOMLER_CAPS_PROGRESS:-`, so a death names it.

| Step | What | A failure |
|---|---|---|
| (before) | FFmpeg loads in the child | `setup: FFmpeg is not available in this process`; no cell tried |
| `devices` | device A on the adapter that owns the primary output, the device the `gpu` phase proves QSV's GPU input on (`primary_output_device`, `agents/roomlerd/src/system_context/dxgi_direct.rs:1760`); device B on A's adapter, found by its LUID (`EnumAdapterByLuid`) and made as the DXGI arm makes its own (`device_on_luid`, `agents/roomlerd/src/capture/gpu_shared.rs:212`) | `setup: devices: …`; no cell tried |
| `slots` | three 480×270 BGRA textures made on A with `SHARED_KEYEDMUTEX \| SHARED_NTHANDLE`, each opened on B through its NT handle now, never at a first frame, as S13 found; both devices' multithread protection on; B marked (`SharedSlots::new`, `agents/roomlerd/src/capture/gpu_shared.rs:292`) | `setup: slots: …`; no cell tried |
| `open:<cell>` | the cell opened on B with B as its GPU-input device (`gpu_hint::opening_on`), and it must take GPU frames | that cell refused: `open: it opened on CPU frames (<reason>)`, or the open's error |
| `handoff:<cell>` | four frames, each in the session's own form (`SharedSlots::hand_over`, `agents/roomlerd/src/capture/gpu_shared.rs:390`, FR-167 D29): written on A into the next slot (A acquires with the slot's key, waiting at most 20 ms, releases with 1 and flushes), taken by B at once (0 ms), copied into a texture of a pool on B, released with 0, and encoded from there as a pooled frame on B. The fourth frame writes the first slot again, with key 0. The frames must encode to bytes (`hand_over`, `agents/roomlerd/src/encode/caps/shared.rs:628`). So the proof covers the B-side copy a session's frame takes | that cell refused: `handoff: slot <n>: on A: A's AcquireSync(<key>) on slot <n>: …`, `handoff: slot <n>: B's AcquireSync(1): timeout` (or `abandoned`, `hr=0x…`), `handoff: slot <n>: B's pool: …`, `handoff: 4 frames across the hand-off encoded to nothing` |
| `teardown` | the slots and both devices dropped, as a session's end will drop them | every cell: a death here comes before the answer is printed (below) |

The child's acquires wait as a session's do: A at most 20 ms (`SESSION_SYNC_MS`), B not at all
(`B_SYNC_MS`), so a slot nobody releases costs the cell, not the child's whole bound. Every wait is
clamped to 1 s (`MAX_SYNC_MS`), an `INFINITE` one included. `AcquireSync`'s answer is read raw
(`classify`, `acquire_sync`, `agents/roomlerd/src/capture/gpu_shared.rs:179-196`): `WAIT_TIMEOUT` (0x102) and `WAIT_ABANDONED`
(0x80) are codes ≥ 0, which the windows crate's `Result` maps to `Ok`, and only `S_OK` holds the
mutex. An abandoned slot is retired, since its contents and its mutex are undefined.

**An answer counts only from a child that ended clean** (`proof_of`,
`agents/roomlerd/src/encode/caps/shared.rs:378`). In the probe's phases a report the child
printed stands however it ended afterwards. Here the answer is printed after the teardown, and
a death after it (a driver's unload at exit) fails the proof too: the daemon tears the same down
at every session's end.

| The child | The proof | Logged once |
|---|---|---|
| ended clean, with its answer | `proven: <cells>`, then each other cell with the step it stopped at and why, and `setup: …` when no cell was tried | `info` when a cell is proven ("later sessions take device B for these cells"), else the `warn` below |
| died of a fault (`is_fault`'s list, the planted fault's `0xC0000409` included) | `failed: fault (<status>) at gpu-shared:<step>` | `warn`: "sessions keep one device until the next start, and the daemon is unaffected (rc_media_legacy=zero_copy_shared turns the path off)" |
| died any other way (an EDR's terminate, an OOM kill) | `failed: killed (<status>) at …` | `warn` |
| ran out of time, or ended with its output cut off | `failed: out of time at …`, with `, and it would not die` when the kill failed | `warn` |
| ended clean with no answer | `failed: it ended with no answer` | `warn` |
| never started: a probe child stuck in a driver, no path to its own binary, a failed spawn, no thread | `failed: not started: …` | `warn` |

**The gate** (`shared_gate`, `agents/roomlerd/src/encode/ffmpeg/gpu_input.rs:202`).
`gpu_input::plan` reads every gate at an encoder's open
(`agents/roomlerd/src/encode/ffmpeg/gpu_input.rs:133`). After the probe's proof and R17's landed
mark, a device that carries R5's mark (`shared_mark`,
`agents/roomlerd/src/capture/gpu_shared.rs:134`) also needs the cell's `gpu-shared` proof from
this process. Without it the cell takes CPU frames, `input_reason=unproven`, and the warn line's
`detail` says why:

| `detail` | The proof | Means |
|---|---|---|
| none: GPU input on B | answered, the cell proven | the child opened the cell on B, and frames A wrote encoded there |
| `gpu_shared:not_asked` | not asked | no session in this process asked |
| `gpu_shared:running` | running | the child is running |
| `gpu_shared:not_proven` | answered without the cell | the child ended clean: the cell was refused at a step, or the devices or the slots were not made |
| `gpu_shared:failed` | failed | the child faulted, was killed, ran out of time, ended with no answer, or never started |

The gate is the floor, not the road: a session takes device B only where the proof admits every
cell its panel's vendor could open on it (the claim, below), and the gate holds at every open all
the same. A device with no mark reads nothing here, and a
process that never marked one makes no call it did not make before (`SHARED_ANY`,
`agents/roomlerd/src/capture/gpu_shared.rs:98`). The mark is private data under a GUID of our
own, set when the slots are made (`mark_shared`, `agents/roomlerd/src/capture/gpu_shared.rs:124`). The probe child is exempt, as it is from
the `gpu` phase's proof and R17's landing: proving the form is its job (`in_probe_child`).

**The planted fault and the diagnostic.** `roomlerd gpu-shared-smoke` runs the parent's real
path by hand (`smoke`, `agents/roomlerd/src/encode/caps/shared.rs:715`): the same spawn, bounds,
job tie and reading of its end as a session's ask, outside the process's proof. It prints how the
child ended, its lines, and the proof it leaves (`proof: proven: h264_qsv; hevc_qsv: open: …`),
and keeps nothing.

| Flag | Default | What |
|---|---|---|
| `--cells` | `h264_qsv,hevc_qsv,av1_qsv` | the cells to prove, or `none`: then the child makes the devices and the slots, tries no cell, and tears down. A cell takes GPU frames only where `zero_copy` admits it. The diagnostic loads no config (`agents/roomlerd/src/app.rs:2480-2482`), so without `ROOMLERD_ZERO_COPY=1` in its environment each cell opens on CPU frames and is refused (`open: it opened on CPU frames (default_off)`), as `gpu-cross-smoke`'s cells are (above) |
| `--fault <step>` | none | the child aborts as it announces that step: `0xC0000409`, a fault by `is_fault`'s list. One of `devices`, `slots`, `open:<cell>`, `handoff:<cell>` and `teardown`, with a cell of the run; any other name is refused before the spawn, because it would never fire (`fault_names_a_step`, `agents/roomlerd/src/encode/caps/shared.rs:749`). The child's inputs travel as ONE variable, `ROOMLERD_CAPS_GPU_SHARED_INPUT` (JSON: the cells, the fault), and every spawn removes it unless its caller names it (`agents/roomlerd/src/encode/caps.rs:1532`), so a service whose environment carries one plants nothing |

**S13 on Intel.** FR-135 §8.2's S13 asks whether two devices cost at most 1 ms p50 a frame on an
Intel iGPU, with encode p90 within ±0.5 ms of one device. No bench answers it: Smart App Control
on the Intel iGPU host refuses any unsigned program (FR-135 §13, 2026-12-02 and 2026-12-15). R5's
canary does, in the signed daemon, with the bench's per-frame counters in PR 2's window line
(below). R5's QSV flips wait for it, under D2 and D16.

#### The session's form (PR 2, FR-167 D29)

**Where it runs.** The SYSTEM worker's DXGI-direct arm, for a session whose `zero_copy_shared`
path is on. `dc_open` reads the path once, at the pump's open, into
`capture::pace::Open.zero_copy_shared` (`agents/roomlerd/src/capture/pace.rs:634`), and the worker
makes the session's home from it (`home_for`,
`agents/roomlerd/src/system_context/zero_copy_shared.rs:103`). With the path off the worker makes
no home, and every new call site is behind it. WGC and scrap sessions, and the User worker, are
unchanged.

**The claim** (`Home::at_open`, `agents/roomlerd/src/system_context/zero_copy_shared.rs:385`;
`claim`, `:206`). It is read once a capture, at its first DXGI-direct open, and held for that
capture's life, its resets' included, as R17's is. A pump that reopens its capture (a capture
error, a persisted transport flip, R4b's stage) starts a new capture, which reads the claim
again; the capture hold below is read once a pump. The capture opens before the codec is known, so a session takes device B only where
the `gpu-shared` proof covers EVERY proven GPU-input cell of the panel adapter's vendor, and at
least one: a session whose cell is unproven on B would read every frame back. Only QSV cells are
asked of the child, so an NVIDIA panel reads `not_proven:<an NVENC cell>` and keeps one device.
That rule is one predicate, `covers` (`agents/roomlerd/src/encode/caps/shared.rs:174`), which the
capture hold reads too (below, [FR-167 D31](fr/FR-167-rc-media-pipeline-finished.md#d31-the-capture-hold-and-the-claim-read-one-predicate)). A
refusal keeps today's form, and its word is in the claim's info line:

| Refusal | Means |
|---|---|
| none: the session is claimed | its frames go out on device B, and never on A's own pool |
| `zero_copy_off` | GPU frames are off at the open (`gpu_frame::gpu_frames_at_open`) |
| `cross_adapter` | R17's route across adapters claimed the session first |
| `no_cell` | the panel's vendor has no proven GPU-input cell |
| `running` | the child is running: this session's own open started it, so the first session keeps one device |
| `failed` | the child did not end clean, or never started |
| `not_proven:<cell>` | the child's answer lacks one of the vendor's cells |

**The exclusion runs both ways (#5010).** Whichever form claims a capture first holds it for the
capture's life, and the other refuses it, so the two claims never hold together:

| Claimed first | The other refuses, with its word | Read where |
|---|---|---|
| R17's route (`cross_adapter`) | this form: `cross_adapter`, at its first open, held for the capture | `Home::at_open`, `agents/roomlerd/src/system_context/zero_copy_shared.rs:385` |
| this form (`zero_copy_shared`) | R17's route: `zero_copy_shared`, at that open and every later one, whatever class a later open reads, said once in its info line | `agents/roomlerd/src/system_context/cross_adapter.rs:501`, from `holds` (`zero_copy_shared.rs:113`) |

R17's route reads its class again at every open, so before #5010 it could claim a session at a
later open that this form already held (a class read that erred, an NVIDIA adapter that arrived
mid-session), and the session's missed frames then crossed to NVENC's device. A held frame's
branch order is one pure function, `route` (`zero_copy_shared.rs:137`, every row tested): a shared
claim wins, so a claimed session's misses and falls go to the CPU, never across and never on A's
pool.

**Each frame of a claimed session** (`Home::hand_over`,
`agents/roomlerd/src/system_context/zero_copy_shared.rs:468`; `SharedSlots::hand_over`,
`agents/roomlerd/src/capture/gpu_shared.rs:390`). All on the capture thread: A copies the frame
(the desktop, or the VideoProcessor's scaled output) into one of two keyed-mutex slots, releases
it with 1 and flushes; B takes it at once, copies it into a texture of B's own pool, releases it
with 0 and flushes. What goes out is an ordinary pooled frame on B, so the encoder's GPU input,
a readback, the pump's keepalive clone and the recorder take it as they take a frame today. The
arm reads `dxgi-direct-shared` while frames go out on B.

- **B never waits.** On WARP an `AcquireSync` that waits holds the device's multithread lock
  ([FR-167 D29](fr/FR-167-rc-media-pipeline-finished.md#d29-r5s-hand-off-copies-into-device-bs-own-pool-on-the-capture-thread)),
  and B is the encoder's device. So B's acquire is bounded at 0 ms (`B_SYNC_MS`), right after A's
  release and flush on the same thread.
- **A miss costs its frame.** It counts as `sync_timeouts` (or `abandoned`, `sync_failed`), and
  that frame goes out on the CPU. Three running, or anything B, its pool or the slots cannot
  make, turn the session's frames to the CPU for 60 s (`VP_RETRY_AFTER`), then it retries; each
  such move is a ladder entry (`media_plan::capture_step`). A claimed session never hands out a
  frame of A's own pool, which the encoder would follow to A with a reopen.
- **What failed is made again.** A fall drops the slots, and so does A's timeout on a slot (A
  waited `SESSION_SYNC_MS` for a slot B gives back on the same thread, so the slot is at fault) and
  an abandoned or retired one: the next frame, or the retry after a fall, makes them again
  (`slots_made`). B's own timeout keeps them: that is a miss of one frame.
- **A new A** (a lock edge, the re-climb from GDI) makes the slots again on it. **A new LUID, or a
  removed B,** rebuilds B make-before-break (`keep_b`,
  `agents/roomlerd/src/system_context/zero_copy_shared.rs:431`), and the encoder follows it once.
  The rebuild is a ladder entry, `dxgi-direct-shared` to itself with `device_b:rebuilt`.
- **GPU frames off at a later open** (`zero_copy`, read at each open, a `reset`'s included) turn a
  claimed session's frames to the CPU, one move on the ladder (`zero_copy_off`), and never to A's
  pool; an open with them on again sends them out on B.
- **The capture waits for real, where the claim takes B** (FR-167 D31, #5014). A session on GPU
  frames is held to the poll (`dc_held_back`). With `zero_copy_shared` on, the hold lifts only
  where the session's claim will take device B, and the wait in `AcquireNextFrame` then holds only
  A's lock. The hold and the claim read ONE predicate, `covers`
  (`agents/roomlerd/src/encode/caps/shared.rs:174`), of the same cells:

  | Reader | Where, and when | The panel's vendor, from | The proof |
  |---|---|---|---|
  | the claim | `claim` (`agents/roomlerd/src/system_context/zero_copy_shared.rs:206`), at the capture's first DXGI-direct open, held for the capture's life: a reopen reads it again | device A's own adapter (`vendor_cells`, `:176`) | asked: the first ask starts the child (`ensure`) |
  | the capture hold | `shares_with` (`agents/roomlerd/src/capture/pace.rs:446`), at every capture (re)open (FR-167 D32, #5025): the pump's first open (`hold_at_open`, `:105`), each inline reopen with `zero_copy_shared` or `cross_adapter` on (`dc_reopen`, `:229`), and a capture stage's reopen (`dc_restage`, `:273`). It is read before the capture's device exists | ONE walk per open to the adapter that owns the primary output, the one device A is made on (`gpu_cross::panel_now`, `agents/roomlerd/src/system_context/gpu_cross.rs:141`). R17's hold reads the same walk | read, never asked (`current`) |

  The hold reads the proof first. A proof that proved no cell covers no list
  (`Proof::proves_none`, `agents/roomlerd/src/encode/caps/shared.rs:144`), so a User worker
  (whose proof is never asked), a first session and a failed child keep the hold and walk no
  adapter. A walk that fails keeps the hold. The hold's info line, `FR-167 R5: zero_copy_shared is
  on for this session: its capture hold reads the gpu-shared proof`, carries `shares` and `why`:
  `covered`, one of the claim's words above, one of the proof's (`not_asked`, `running`,
  `failed`, `none_proven`), or `walk_failed:<why>`.
- **What one predicate ended (#5014).** Before it the hold asked whether the process's proof
  answered every cell it was asked, and it lifted the hold of sessions the claim refused: a panel
  of another vendor than the proof's (an NVIDIA-driven output on a hybrid laptop after an Intel
  session answered the proof), and a GPU-input cell adopted after the proof (`caps::arm_retry`'s
  ladder). Such a session waited in its capture and kept one device, and a capture that waits
  hands out no GPU frame of its own device, so every frame was read back on the CPU for the
  session's life. `the_capture_hold_lifts_exactly_where_the_claim_takes_device_b`
  (`zero_copy_shared.rs`) reads the two readers row by row.
- **What reading at every open ended** ([FR-167 D32](fr/FR-167-rc-media-pipeline-finished.md#d32-the-capture-hold-is-read-at-every-capture-reopen-by-one-walk),
  #5025). Before it the hold was read once a pump and the claim once a capture, so a dock
  mid-session followed by a reopen (a capture error, a persisted transport flip, R4b's stage)
  read the new panel in the claim only: on an NVIDIA-driven screen after an Intel open, the pump
  still waited and every frame was read back on the CPU for the rest of the session. Now:
  - **An inline reopen** reads the hold again after its backoff, right before the open, and
    lets go of the old capture first where either capture waits. With both claims' switches
    off it reads nothing new.
  - **A capture stage's reopen** reads it too: the FFmpeg pump's stage, and the VP9-444 pump's on
    `encode_stage` (#5009), each with the `staged` its pump passed at its open. Where the hold
    would now hold, the stage keeps its
    capture paced, because R4b runs no held session, and says so: the info line always, and one
    `rc:media-plan` ladder entry a reopen with the reason `d32:held_at_stage_reopen`, up to four a
    session on a cap of its own (R17's moves never starve it, a full ladder never drops it). That capture reads
    its frames on the CPU until a later reopen the hold lifts (FR-167 D32's residual, ledger
    row `d32:STAGE-HELD-1`).
  - **Between the pump's open and the first claim**, about a second at most on a healthy start
    (`DXGI_INIT_MAX_ATTEMPTS`, 8 tries 120 ms apart), and a re-climb's 5 s or more after a start
    that fell to GDI (`DXGI_RECLIMB_INTERVAL`), the two can still read two panels: speed lost,
    never a stall. A capture on the scrap rung reads no claim at all; its frames are CPU frames
    anyway.
  - **The walk's cost** is `walk_us` on the open's line, `FR-167 D32: one walk at this capture
    open read the panel's adapter for both holds` (`OneWalk::said`, `pace.rs:184`).

**The counters.** One INFO line every 30 s while the session is claimed, beside the worker's
`calls` line (`window_line`, `agents/roomlerd/src/system_context/zero_copy_shared.rs:643`):

| Field | What |
|---|---|
| `form` | `shared` while frames go out on B, `cpu` after a fall |
| `frames`, `cpu_frames` | the window's frames on B, and on the CPU |
| `handoff_p50_us`, `handoff_p90_us` | the whole hand-off on the capture thread: A's side and B's |
| `a_us_p50` | A's acquire, copy, release and flush |
| `b_us_p50`, `b_us_p99`, `b_us_max` | B's acquire, copy, release and flush: a lock tail on B shows here |
| `sync_timeouts`, `abandoned`, `sync_failed` | the misses, by the keyed mutex's answer |
| `falls`, `b_rebuilds`, `slots_made` | the falls to the CPU, B rebuilt, the slots made again |

R5's pair reads the session form's frame p50 and p90 against the one-device form on the same
host. The bar is FR-135 §6.3's +0.3-0.5 ms a frame plus B's copy (`b_us_p50`). Where Intel reads
worse with the copy, R5 stays on one device there, by cell (D29).

### The device is online while its first probe runs (#3439)

Until #3439, `signaling::run` awaited the whole first probe before its connect loop (#2551 put
it there, with the pump gated off), so the control WS opened only after the first answer. On
#3439's loaded guest, a 4-vCPU Windows 11 VM with 8 High-priority spinners for 150 s, a start
that missed the cache stayed offline until the load ended: the WS opened 11 ms after
`caps probe: child reported`, 101–139 s in. Every start that misses the cache pays it, the first
start of every new build included, which is the start an update ends with.

Now the probe has a thread of its own ([`start_probing`](../agents/roomlerd/src/encode/caps.rs#L2597)),
and the start waits [`FIRST_ANSWER_WAIT`](../agents/roomlerd/src/encode/caps.rs#L264), 10 s, for its
first answer. Every healthy host the field has read probed in 0.05–6.8 s (the `probe_ms` reads in
this file), so its hello still carries the whole answer. Past the wait, the loop connects with the
interim answer:

```mermaid
sequenceDiagram
    participant R as signaling::run
    participant P as roomlerd-caps-probe thread
    participant C as probe children
    participant S as server
    participant V as viewer
    R->>P: start_probing
    P->>C: base, then 444 and gpu, bounds as below
    Note over R: waits 10 s at most, the pump gated off
    R->>S: hello with the interim answer, encoder-cells says probing
    Note over S: the row is online: exec, SSH, tunnels and the overlay work
    V->>S: rc:session.request
    S->>R: rc:request
    Note over R: held in its connection: no answer yet
    C-->>P: the first answer
    P->>R: the generation moves, and news wakes every connection
    R->>S: heartbeat at once, with the answer
    R->>S: the held request, handled with what is left of its window
```

| | Before the first answer | Once it lands |
|---|---|---|
| The device's row | online, with the interim answer: the cells that need no driver and no encoder open (OpenH264's), no DataChannel transport, `unavailable["encoder-cells"]` code `probing` | the answer, at once rather than within a beat |
| `rc:request` | held in its connection ([`held_requests`](../agents/roomlerd/src/held_requests.rs)) | handled, its consent windows less the wait, rounded up to whole seconds |
| A held request whose window runs out | dropped unanswered, and the hub's own consent timer ends it (`ConsentTimeout`) | — |
| `rc:terminate` for a held request | drops it | — |
| A connection that drops | its held requests go with it, and the hub pushes a pending request again to the next one | — |
| exec, SSH, tunnels, the overlay | work: the hello carries every verb | work |
| The companion's encoding card (LocalAPI `EncoderCaps`; on a Linux system install over the person socket, since #3831) | `not_probed` | the cells |

Why a request waits rather than being served from the interim answer: no driver code runs in the
daemon until a child has opened that cell, and a session opens Media Foundation in the daemon
whatever the caps say (`open_default`). Served early, a host whose driver faults there would crash
on every start with a viewer that reconnects by itself, before its probe could finish: #2551's
crash loop in a new place. Why not refused: on a host that is only slow, the answer lands inside
the window, and the session starts a few seconds late.

⚠️ **Nothing the signalling loop reads of the caps may wait for the probe.** It reads
[`answer_now`](../agents/roomlerd/src/encode/caps.rs#L250), the answer in force or the
interim one, at the hello, the heartbeat, a request and an offer. A `detect()` there blocks a runtime
thread on the probe's lock while it runs, and a select loop blocked inside an arm is a pump stall
that the watchdog ends at 90 s.

⚠️ **The first answer moves the generation too**, once it is stored
([`detect`](../agents/roomlerd/src/encode/caps.rs#L2582)), and a watch on it
([`news`](../agents/roomlerd/src/encode/caps.rs#L237)) wakes every connection, whose heartbeat
then re-announces. Before, only a later try's answer moved it, so a row that said hello with the
interim answer would have kept it.

**A starved child is not reported as a driver hang.** At a child's bound the parent reads the
host's idle CPU since the spawn and the child's own CPU time
([`host_cpu`](../agents/roomlerd/src/encode/host_cpu.rs): `GetSystemTimes` and `GetProcessTimes`
on Windows, `/proc/stat` and `/proc/<pid>/stat` on Linux), and the host's again over the kill
wait. With under 5 % idle, and a child that had under a tenth of its bound in CPU, the log says the
child was most likely starved, with the numbers (`host_idle`, `host_idle_while_dying`,
`child_cpu_ms`). Otherwise it keeps the driver's wording, with the numbers. On #3439's guest every
killed child did die, 9–26 s after its kill, with the load still on: a process that is not
scheduled cannot finish dying either. Nothing the probe decides changes: the bounds, the Media
Foundation deny and the retry stay as they are. A spawn that took over a second says so
(`spawn_ms`), so a field read can tell process creation itself from what came before it.

### A dead child costs the cell it died in

`base` is still one process, and three vendor faults have now landed in it: Intel's
VUYX open, radeonsi's flush, and AMD's `amdenc64.dll` on `hevc_vulkan` (#3267). The
last one cost a Radeon laptop its RTX 5090's three NVENC cells and all four
DataChannel transports for 4 h 22 min, and the viewer looked healthy throughout.
So `base` announces every open (`ROOMLER_CAPS_PROGRESS:<name>:<chroma>`, and
`ROOMLER_CAPS_PROGRESS:-` once it has ended, its teardown included), and the
parent runs it again ([`run_base`](../agents/roomlerd/src/encode/caps.rs#L980)).

```mermaid
sequenceDiagram
    participant P as parent (worker)
    participant C as base child
    P->>C: run 1, nothing denied
    C--xP: dies, last_open = hevc_vulkan:yuv420, 0xc0000005
    Note over P: a suspect, not a verdict:<br/>a transient must get the chance to pass
    P->>C: run 2, nothing denied
    C--xP: dies in the same open, 0xc0000005
    Note over P: confirmed: denied and kept
    P->>C: run 3, ROOMLERD_ENCODER_CELLS_LEARNED=hevc_vulkan:yuv420
    C-->>P: ROOMLER_CAPS_JSON (11 cells)
    Note over P: 444 and gpu children as usual,<br/>then stored in caps-cache.json with the list
```

What earns a cell a place on the list:

| The child ended | With `last_open` | Next run | The deny |
|---|---|---|---|
| a fault's status, in the same cell as the run before | named | without the cell | **confirmed**: cached |
| a fault's status, first time in this cell | named | unchanged | none yet: a clean next run leaves the matrix whole |
| any other death, in the same cell as the run before (a kill, an `exit()`) | named | without the cell | this process only; the result is not cached |
| hung for 60 s | named | without the cell, no confirming run | this process only; the result is not cached |
| any death | none, or `-` | unchanged, once | none. A second one gives up: no hardware, not cached |

**Giving up** means no hardware, and not no video. When `base` is out of runs or time or
has no cell to blame, one more child (`ROOMLERD_CAPS_PHASE=software`) opens libvpx and
nothing else, because libvpx needs no driver. The host keeps `data-channel-vp9-444`
instead of falling to the RTP track, and answers like any host with no hardware
encoder. It is a child and not an open in the daemon because this is a host whose probes
have been dying. Only if that child dies as well is the answer the driver-free caps.

A **fault's status** ([`is_fault`](../agents/roomlerd/src/encode/caps.rs#L602)) is
what a driver leaves when it faults, and not what someone else leaves when they end
the process. On Windows that is a short list of exception codes a thread raises on
itself: access violation, illegal instruction, the arithmetic traps, stack overflow,
heap corruption, a fast fail, an uncaught C++ exception (`windows_fault_code`). The
list names what counts, so an NTSTATUS nobody has met cannot keep a healthy cell out
for a day, and missing a real fault costs only a re-test at the next start. And 255,
because 2 of the 7 AMD deaths read `exit code: 255` with an Application Error event
for the same fault behind each; that Windows Error Reporting's termination is the
source is a guess. On Linux and macOS it is SIGSEGV, SIGBUS, SIGILL, SIGFPE or SIGABRT,
never SIGKILL (the OOM killer, an EDR) or SIGTERM.

⚠️ **Two faults in a row are good evidence, not proof.** A GPU reset can land on both, and
so can a driver that dereferences a failed allocation on a host short of memory. So an
answer with a learned deny stands for a day where a clean one stands for a week
(`MAX_AGE_LEARNED_SECS`), and any key mismatch throws the list away with the file. The
next probe starts with nothing denied and tests the cell again. A driver update
changes the hardware fingerprint, so a vendor's fix heals with nobody acting. A new
build does the same, and so does any change to a `ROOMLERD_*` knob, which is how an
operator forces a re-test: set or clear any config key that feeds one, then restart.
The day is read at a start, so a daemon that stays up keeps its list until it restarts,
as it keeps the rest of its probe.

⚠️ **The learned list is not `encoder_cells_deny`.** That key still REPLACES the
built-in list, and still goes back to it when cleared. The learned cells add to
whichever list is in force (`cells::denied_cells`) and are never written to the config.
`none` empties the operator's list and leaves them alone. `caps_learn_deny = false` is
the way past them, and the kill switch: one child, and its death means the driver-free
caps, as before.

⚠️ **A session honours the same list, because the same fault would end the worker.**
The FFmpeg cascades read it through `cells::names_420` / `names_444`, the rebuild
through `new_preferred`. A cell learned in 4:2:0 takes its 4:4:4 form with it: the
`444` child never tested that form, and `chroma_pref` is the controller's word, which
nothing checks against the hello. Media Foundation (`h264_mf`, `hevc_mf`, `av1_mf`) and
libvpx (`vp9_libvpx`) refuse in their constructors, so the names work in
`encoder_cells_deny` too. A process the worker starts gets the list as
`ROOMLERD_ENCODER_CELLS_LEARNED` (`learned_for_child`): the probe's next child and a
recorder. A `roomlerd record` run by hand and the recording editor's `media export` do
not get it, and a fault there costs that process alone. `encoder-smoke --name` still
opens what it is told to: driving a denied cell under the harness is what it is for.

**The cost.** `base` runs at most 9 times per probe (four cells at two deaths each, and
the run that reports), and no run starts more than 90 s after the first. One child is
bounded at 70 s: the 60 s timeout, then 10 s for the kill to land and its stdout to end
(`KILL_WAIT`). The worst case is therefore 90 s plus one child, 160 s against 60 s before;
with the 4:4:4 and GPU children, 300 s against 180 s. Giving up adds the software child and
takes those two away, so that path tops out at 230 s. It needs a host whose children each
take a minute. The start waits for the probe 10 s at most, with the watchdog's pump gated
off ([above](#the-device-is-online-while-its-first-probe-runs-3439)), so past that this is time
the device is online without its hardware and a session waits, and only on a cache miss.
Nothing reads that time as a hang: the pump is gated off for the wait, the probe runs on its
own thread, a service manager watches for an exit and not for a hello, and the crash-loop
detector counts unclean exits. Measured on the dev box
with AMD's real fault (a debug build, run by hand from Git Bash): two deaths and a report
in 7.2–7.8 s, against 3.4–3.8 s for the same probe with the cell denied from the start. A
hung child (suspended, standing in for a driver) cost 63 s, and two of them, which is
giving up, 120 s. Those deaths took 1.9–2.1 s each and left no Application Error event.
Under the service each of the same faults took
3.9–15 s (the log of 2026-11-01), so expect 15–35 s there. A healthy host pays nothing:
one run, and two more lines per open on a pipe.

⚠️ **A kill may not land, and a pipe may not end** (#3273), and nothing restarts a worker
during a probe, so an unbounded wait for either keeps the device offline until someone
acts on the host. A child stuck in a kernel call does not die until that call returns, and
a GPU driver hung in a kernel wait is the way to get there. Its stdout stays open while it
or anything it started holds the write end, and that can outlive a child that exited
cleanly, which `TIMEOUT` never bounded. So
[`wait_for_child`](../agents/roomlerd/src/encode/caps.rs#L1973) waits for neither past the
bound above and keeps what arrived by then, and the log says at WARN when it stopped reading
before the pipe ended (`Run::cut_off`). The child stays behind, on a thread that reaps it if
the call ever returns, and the log says so at ERROR. At most 4 can stay behind per start
(a run stuck in an open, a run that reports and sticks in its exit, then `444` and `gpu`):
280 s and 8 parked threads. Nothing has produced this in the field: a stand-in that is never
sent the kill is a unit test, and a real driver case is unproven. A child that exits while
something holds its pipe is a unit test with a real process on each OS.

**What running out of time costs depends on the child.**

- **In `base`,** a stuck child's `PROGRESS` line costs it one cell, denied for this process
  like any hang. If the next run sticks in the same driver, the budget above ends the runs
  and the software child answers: the device comes online with no hardware, and that is the
  point.
- **A child that would not die**, in any phase, a `base` child that reported first included
  (#3280), also takes `h264_mf`, `hevc_mf` and `av1_mf` with it
  ([`media_foundation_denies`](../agents/roomlerd/src/encode/caps.rs#L691)). `encode::open_default` runs Media
  Foundation's cascade in the daemon whatever the caps say, on a wait with no bound, so a
  session on that host would run the same vendor's code in-process. With `h264` chosen it
  takes OpenH264 instead. With `av1` chosen it gets no video until #3279 lands: `av1_mf` is
  denied, an FFmpeg AV1 cell that opened still puts `av1` in `codecs`,
  [`pick_best_codec`](../agents/roomlerd/src/encode/caps.rs#L5257) puts it first, and
  `MfEncoder::new_av1` refuses. A report that came before the stuck child stops offering those
  cells, so the hello does not promise what a session is refused. Only a kill that landed
  within its bound keeps Media Foundation: a later kill on a thrashing host reads as "would
  not die". [A later try](#a-host-that-ran-out-of-time-gets-another-try) is what brings the
  cells back. A try's own stuck child takes them only once no session is live or has asked in
  the last minute, and the answer in force stops offering them then.
- **A `444` or `gpu` child** costs those forms and names no cell. Only a fault's death counts
  as an answer about the host, and stays cached as it always was
  ([`PhaseGaps::note`](../agents/roomlerd/src/encode/caps.rs#L1185)). Anything else keeps the answer out of the cache
  (`why_not_cached`), so the next start asks again: a hang, an answer lost to the bound, an OOM
  kill, an EDR's terminate, a child that could not start. An answer it printed stands however
  it ended afterwards, as `base`'s does. A host where the form really hangs pays that child's
  bound at every start, up to about 145 s; before #3273 it paid once and a hit did not ask
  again for a week. No known host does this. `probe_cached` and `probe_ms` in the fleet read
  would show it.
- **A report lost to the bound on the read** reads as a clean exit with no report: no second
  run, and in `base` no hardware until a later try or the next start.
- **A child that was not started, on Windows, because another program has our program's file
  open** (`Ending::Held`) says nothing about the host, in any phase. Our program never waits for
  another program that has a file open: the daemon asks for it for at most 5 s with an open that
  answers at once (`kept_for_the_start`, over `no_wait::keep`), or until a session asks for the
  host, and keeps it open across the start. No cell is denied and nothing is cached for such a
  child, and [the same try](#a-host-that-ran-out-of-time-gets-another-try) is made again after a
  minute. A `gpu-cross` or a `gpu-shared` one leaves its question open: the next session asks
  again.

### A host that ran out of time gets another try

The first probe holds every session until it answers
([#3439](#the-device-is-online-while-its-first-probe-runs-3439)), so its bounds cannot grow: a
higher bound is a longer wait for a session on a host with a real hang. A host that is merely
slow can still hit them (one
thrashing at boot, an EDR scanning a driver DLL on its first load), and it then loses what that
child would have said until the next start, which on a server can be months away. So a first
answer that ran short of time arms one thread that tries again by itself, with more time and
no restart, never blocking the start or a live session
([`arm_retry`](../agents/roomlerd/src/encode/caps.rs#L3830), #3280). A cache hit or a complete answer arms nothing, so a
healthy host runs none of this. The first probe's own thread arms it once the first answer
exists (`start_probing`, #3439), once per process however many organizations it serves, and
`roomlerd caps` never does.

```mermaid
sequenceDiagram
    participant W as worker
    participant T as later try, its own thread
    participant C as probe child
    participant S as server
    W->>C: first probe, base, 60 s
    W->>S: hello at 10 s, the interim answer, encoder-cells says probing
    C--xW: hung with no cell to blame, twice
    W->>S: heartbeat at once, no hardware, encoder-cells says probe-short
    W->>T: arm_retry
    Note over T: a minute with nothing live
    T->>C: try 1, base, 2 min
    C-->>T: ROOMLER_CAPS_JSON
    Note over T: weigh keeps every form and finds no shortfall, so adopt
    T->>W: deny list, then GPU forms, then the answer, then the generation
    W->>S: next heartbeat carries the new caps, same connection
```

**What counts as out of time** ([`Shortfall`](../agents/roomlerd/src/encode/caps.rs#L1140)):

| How the probe ended | Reads as | A try? |
|---|---|---|
| A report from every child it asked | an answer, even "no hardware" | no |
| A blind hang, then a report | an answer: no cell was lost | no |
| Clean exit, the pipe ended, no report | no answer, and time has nothing to do with it | no |
| A fault twice in one cell | a fault: learned, and cached | no |
| Any other death twice, or twice with no cell | not time | no |
| The child could not be spawned | not time | no |
| Hung in a named cell | out of time: short by that cell | **yes** |
| `base` gave up and any of its runs hung or was cut off, or it passed its budget | out of time: no hardware | **yes** |
| A `444` or `gpu` child hung or was cut off | out of time: short by those forms | **yes** |
| A child that would not die | out of time: short by the Media Foundation cells, whatever else it left | **yes** |
| A child that was not started (`Ending::Held`), and none that ran out of time | not time, and no word about the host | **yes**, the same row again after 1 min |

**The table** ([`LADDER`](../agents/roomlerd/src/encode/caps.rs#L3381)). Each try is a whole probe, `base` and then `444`
and `gpu`, because its answer has to stand alone. A later try has an answer in force to fall
back on, so it runs no software child.

| Try | Waits after the last one ended | Child bound | Read and kill wait | `base` budget |
|---|---|---|---|---|
| first probe | at start: the start waits 10 s for it, a session all of it | 60 s | 10 s | 90 s |
| 1 | 1 min | 2 min | 20 s | 3 min |
| 2 | 10 min | 4 min | 40 s | 6 min |
| 3 | 1 h | 8 min | 80 s | 12 min |
| 4 | 6 h | 8 min | 80 s | 12 min |
| 5 | 24 h | 8 min | 80 s | 12 min |

**What stops it** ([`weigh`](../agents/roomlerd/src/encode/caps.rs#L3494), [`climb`](../agents/roomlerd/src/encode/caps.rs#L3532)): an answer with no
shortfall, which is the normal end; a try that ends short for a reason other than time; the
same named cell running out of time again, which is the signature of a real hang, and another
try could hold the GPU for minutes on a host someone may be using; the end of the table; the
kill switch; the process ending. The same-cell rule has a cost: a host that needs more than
2 min for one open loses that one cell until the next start. A complete answer that left out a
form in force stops nothing: it is dropped, and the climb goes on with what the last one was short
by, because a `gpu` child that answered nothing, or an open that came back as software under load,
may answer next time. Two ways to run out of time arm nothing, both narrow: the software child
hanging after `base` gave up for another reason, and a named cell whose child died with its pipe
cut off, twice, which is denied as a death and not for want of time.

**Never stacked, and a learned deny holds.** A child that would not die is counted until the
call it is stuck in returns, and no try starts while one is, so the table's clock stops
([`quiet`](../agents/roomlerd/src/encode/caps.rs#L3423)). One that never comes back means no more tries, which is right:
the driver has not recovered. A try whose own child would not die starts no more children, because
they could only pile onto the same driver; a first probe has no answer to fall back on, so it goes
on. Each try hands its children their own list
([`list_for_a_try`](../agents/roomlerd/src/encode/caps.rs#L3430)): everything learned except what is there only for want of
time. A fault's deny and a double kill's stay on it. It goes to the child directly, so the
daemon's list never relaxes while a cell is being tested, and a session keeps honouring the list
in force. A fault a try confirms joins the daemon's list before that try's next child starts,
whatever becomes of its answer. The answer in force stops offering that form at the same moment and
says why, and every row hears of it within a beat ([`withdraw_refused`](../agents/roomlerd/src/encode/caps.rs#L3668)), because a session asking in
the rest of the probe would otherwise pick a codec its open is refused, and an RTP track binds to
its codec first. The form a cell opens first takes the cell with it, as the next answer would:
4:2:0 for an FFmpeg cell, whose 4:4:4 is the `444` child's question, and 4:4:4 for libvpx, whose
4:2:0 open sits behind it. That is all a fault costs: what the same try lost for want of time stays
in force, and a later answer that cannot hold the form can still go in.

**The Media Foundation deny comes back the same way.** It is marked as out of time
(`LearnedDeny::timed_out`), so it is off the next try's list, and that try can only start once
the stuck call has returned, which is the first evidence that the driver recovered. If its
`base` child reports, every open behind it came back, and adopting that answer takes the cells
off the daemon's list. The next session is back on Media Foundation with no restart. If it hangs
again, the cells stay off. A unit test shows this on the list; a real driver is unproven, because
nothing has produced a stuck child in the field.

**A live session is never touched.**

- `detect()` never waits for a try. It reads the answer in force.
- No try starts while a session is live, a recording that outlives one included
  (`RcSessionRegistry`), beside a local recording, whose child opens the same encoders, or within
  a minute of a session asking, and the clock stops for that too.
  Whatever held it back, a try then owes a minute with nothing going on (`after_a_look`), however
  long ago that session asked: it may only just have ended, and its viewer may be reloading the page.
- **A session stops a try.** [`session_asked`](../agents/roomlerd/src/encode/caps.rs#L3406) runs when `rc:session.request`
  arrives, before the consent prompt and ahead of the delegation to a Mac's GUI worker, which is
  earlier than the registry can say: a session enters that only after its peer is built and its
  pump has started. It runs again at the session's offer, because a consent wait can outlast the
  minute a try holds off for (`prompt_then_email` waits minutes). The try's child is killed at its next 50 ms poll. The try is lost and not
  counted: the same row runs again once nothing has been live or asked for a minute.
- **An answer is adopted only with nothing live.** The GPU-input lists and the deny list decide
  what an encoder open may do, and a session that opened its capture under one list must not
  rebuild its encoder under another.
- **A stuck child does not take Media Foundation from under one.** A first probe's child that would
  not die costs those cells at once, with nothing live to touch. A try's waits until no session is
  live and none has asked in the last minute ([`hold_media_foundation_back`](../agents/roomlerd/src/encode/caps.rs#L3710)): a live session's encoder
  may rebuild at the next change of size, one that just asked may have picked such a cell and be
  about to open it, and a refusal there is no video, where the open has so far been fine beside that
  child. It is a level, so a child that came back first costs nothing. When the cells go, the answer
  in force stops offering them, as for a fault. A session starting beside a live one, or within that
  minute, can still open them.
- **An offer reads its picks again** ([`picks_at_the_offer`](../agents/roomlerd/src/encode/caps.rs#L5278)). A session picks its codec and transport
  at its request, before consent, and a person can take longer than that minute (`prompt_then_email`
  waits minutes). So its offer reads both against the answer in force (`answer_now`, which never
  waits for a probe, #3439): what has gone is picked again by the
  request's own rules, and a pick still offered stays, even beside a better one that has appeared
  since. On the RTP track "still offered" means its opener can open it, and a session that just lost
  its DataChannel picks again (`session_codec`, below). A track bound to a codec its open is refused carries no video, and a DataChannel pump with no
  cell left ends. A GUI worker's picks stand: the daemon made them, from an answer the worker does not
  hold.

Stopping the child, rather than letting it run beside the session, is deliberate. This host is
slow by definition, so at the top of the table a session could share the GPU with a child for about
25 min, and a hung child can hold an encoder session or a driver lock that the session's own open
then waits on with no bound. A try has no value until it finishes, so losing one costs only time.
It does cost something: a host with sessions back to back gets no try until there is a gap of a
minute plus a try's length. A session still pays the kill's own time, which on a thrashing host may
be seconds, and a child stuck in a kernel call cannot be stopped at all.

⚠️ **A delegated session is not in the root daemon's registry.** On a supervised Mac it stops a
try when it asks, and a try can start a minute later while it is live. That needs a Mac whose first
probe ran out of a minute, on a probe that takes about 120 ms there. The GUI worker climbs too, on
its own answer and for its own sessions; that answer is not on the wire.

**What adopting changes** ([`adopt`](../agents/roomlerd/src/encode/caps.rs#L3785)). An answer is adopted when it keeps every
form in force, with hardware still hardware, and has no shortfall or has more forms. So a try
cannot take a form from a host: what a fault costs has already left the answer in force. A try that
loses to the answer in force is dropped. It moves the fields a cache hit takes
(`take_probed_fields`), plus `probe_ms`, `probe_cached`, `unavailable["encoder-cells"]`, the learned
list and the GPU-input lists, in that order for the lists: list first, answer second, generation
last. The IDR verdict moves only if this process has none yet, because that one is first writer
wins. The config-derived words stay as they are. The GPU-input lists are an `RwLock` rather than a
`OnceLock` for this: a first answer installs even an empty list, so a later one could never have got
in.

**How it reaches the server and the viewer.** The hello and the heartbeat announce one snapshot
(#3992). One function reads every word a connection announces, the answer's generation first
([`Announcer::now`](../agents/roomlerd/src/signaling.rs#L9316)), and one builds the caps from it
([`Announcer::caps`](../agents/roomlerd/src/signaling.rs#L9386)). The hello carries the first
snapshot, and that is what the connection has announced until a beat reads one that differs
([`Announcer::beat`](../agents/roomlerd/src/signaling.rs#L9488)) and re-announces (FR-43 P2c);
the server replaces the row's blob. Only the hello makes that first value, so the comparison
starts from nothing else. The generation is part of that comparison, per connection, with no
wire change, and since #3439 a watch on it wakes every connection, so every organization's row
gets it at once rather than within a beat. A supervised Mac's screen worker wakes the connections
that hold its delegation host the same way: its caps, the person's floor or its leaving, once
stored, move a second watch ([`DelegateHost::news`](../agents/roomlerd/src/delegate.rs#L1751)).
The hello subscribes to it before it reads its words
([`Announcer::hello_with`](../agents/roomlerd/src/signaling.rs#L9465)), so a word said in between
is in the hello or wakes the loop. The beat still decides what is sent, and a word that changes
nothing the row says costs no caps. A reconnect's hello reads the answer in force. A
viewer sees the new matrix at its next page load or 5-minute status read. A session
starting from an older page still gets the new answer for its codec pick, because the agent picks
from the answer in force, and a live session is not renegotiated.

**The cache's rules do not change.** A try's answer goes through `why_not_cached` like a first
probe's, with the key read when the try started, so a short answer is never frozen, and a complete
late answer means the next start is a 0.1 s hit. The file's format does not change.

**The cost.** On a host with a real hang, at most one extra process at a time, for up to about
40 min per try (12 min of `base` budget plus one child, then a `444` and a `gpu` child at their
bounds), and the same-cell rule usually stops it after one try. It blocks nothing, and it gives way
to a session. On a healthy host, nothing.

⚠️ **The deny covers Media Foundation and nothing else in a session.** Capture's D3D calls
still reach the display driver, and the RTP pump opens its encoder on a blocking-pool thread
(`spawn_blocking` in `peer::media_pump`). A hang in an open the deny does not cover costs that
thread and a black session, while the runtime goes on. An older hang whose kill landed could always
reach this state; a stuck child now can too, where before it kept the device offline.

**Where to see it.** The log names the cell and the status at each step, at ERROR once
denied. `roomlerd caps` prints `learned_deny:`. The hello carries it in
`AgentCaps.unavailable["encoder-cells"]` (code `learned-deny`), so a fleet read of
`agents.capabilities` sees it with no server change, and
`scripts/fr97-caps-census.sh` counts it. With no cell to name and an answer short of time, the
same key says code `probe-short`, so a host with no hardware says why instead of looking like it
has none. The word goes when a later try answers, and once the table is done with no answer it says
that the next start is what is left. A row that came online before its first answer says code
`probing` (#3439) until that answer replaces it. No viewer asks for that key, so the person at the viewer is
still told nothing.

## Selection at session time

Preference resolution: **CLI `--encoder` > env `ROOMLERD_ENCODER` >
`encoder_preference` in config.toml > `auto`**. Values: `auto` | `hardware`
(`hw`/`mf`) | `software` (`sw`/`openh264`).

```mermaid
flowchart TB
    START["open encoder for the requested cell"] --> C444{chroma 4:4:4?}
    C444 -->|yes| N444["names_444(codec) minus the denylist,<br/>in cascade order"]
    N444 -->|opened| OK["encode"]
    N444 -->|"none — HEVC / H.264"| PREF
    N444 -->|"none — VP9"| VPX["libvpx profile 1<br/>(a VP9 profile mismatch is a blank canvas,<br/>so never the 4:2:0 cascade)"]
    C444 -->|no| PREF{"preference"}
    PREF -->|software| SW["OpenH264 (H.264 only)"]
    PREF -->|hardware / auto| MFQ{"Windows, H.264 track?"}
    MFQ -->|yes| ADP["for each DXGI adapter:<br/>create D3D11 device, enumerate HW MFTs"]
    ADP --> PROBE["activate + encode ONE probe frame"]
    PROBE -->|ok| USE["use this MFT"]
    PROBE -->|"fail / async-required"| NEXT["next MFT / next adapter"]
    NEXT --> SWMFT["MS software MFT (default adapter)"]
    SWMFT -->|"took the D3D manager,<br/>or preference = hardware"| OK
    SWMFT -->|"auto, and it ignored the D3D manager:<br/>no GPU behind it (#2283)"| SW
    ADP -->|"MF failed outright"| SW
    MFQ -->|"no: a data-channel cell"| FF{"FFmpeg available?"}
    FF -->|yes| CASC["the codec's table in order<br/>nvenc → qsv → amf → videotoolbox<br/>→ vaapi → d3d12va → vulkan"]
    FF -->|no| SW
    CASC -->|none opened| SW
    SW -->|"H.264 track"| OK
    SW -->|"HEVC / AV1 track bound"| NOOP["NoopEncoder — fail closed,<br/>never substitute a codec"]
```

Key properties:

- **The RTP H.264 track never reaches FFmpeg**: Media Foundation, then OpenH264
  (`encode::open`). An MF cascade that ends with nothing goes to OpenH264, not to
  the codec table, so a hardware cell the probe found through FFmpeg does not
  serve this track. FFmpeg's H.264 serves the data channel.
- **`encoder-smoke` asserts what was asked; a session settles for what opens**
  (#3652). A session's track takes whatever its cascade ends on: OpenH264 under
  `hardware` off Windows, the software MFT on a Windows host with no GPU. The
  smoke maps its flags to one cell and passes only when what opened is what was
  asked, by the L1 bench's verdict
  ([testing.md](testing.md#the-plain-smoke-and-the-sweep-judge-by-the-same-verdict)).
  `--encoder hardware` passes only on a hardware encoder; where the track has
  no Media Foundation and FFmpeg is on, it opens the data channel's H.264
  cascade, the hardware H.264 a session gets there. `--name h264_mf` asserts
  Media Foundation on either MFT, as the release lane's Windows smoke does.
- **Probe, don't trust**: every candidate encoder must actually open (and, for
  the MF path, encode a frame) before it is selected — the same trial the
  startup probe runs at 480×270, so the browser is never offered a codec the
  host cannot produce.
- **Fail closed**: once a session's track is bound to `video/HEVC` or
  `video/AV1`, an encoder failure yields a null encoder rather than silently
  switching bitstreams. The RTP pump then ends a session that never painted by
  name, so nobody sits in front of a black picture that reads connected (below).
- **Escape hatch**: `ROOMLERD_HW_AUTO=0` reverts `auto` to software-first
  without a rebuild; `ROOMLERD_USE_FFMPEG=0` removes the FFmpeg backends.
- **Auto does not keep the GPU-less software MFT** (#2283). When the
  default-adapter fallback also ignores the D3D manager, the session gets
  OpenH264 instead (`keeps_mf`), and the log says so. On a VM whose only
  adapter is the Basic Render Driver, that MFT held frames for ~850 ms of
  input to photon on the RTP track, with a quarter of FR-16's L4 probes never
  answered; OpenH264 on the same host measured 37 ms. The same CLSID inside
  the hardware loop, or a fallback that took the manager, may hand frames to a
  GPU and is kept, as it is under an explicit `hardware` preference. Its
  pipeline reports `backend="sw-pure"`.
- Advertised labels look like `mf-h264-hw`, `ffmpeg-hevc_nvenc`,
  `ffmpeg-hevc_vaapi`, `openh264-sw`, `libvpx-vp9-444-sw`; transports like
  `data-channel-hevc`, `data-channel-h264`.
- **Never flush an encoder that never took a frame.** `FfmpegEncoder::drop`
  sends EOF and drains only when `frame_count > 0` (reset on every rebuild, so
  it counts frames sent to *this* inner encoder). A `hevc_vaapi` that had no
  picture issued SEGVs inside `avcodec_send_frame(NULL)` on radeonsi — the probe
  child (open, then drop) died on every start of 0.4.86 on jupiter, and in a
  session the same drop runs in the daemon.

### What a session's RTP track is bound to (#3245)

> With `cell_table` on (FR-167 R10a) the track is bound to the cell table's pick, made at
> the offer from the rows its open walks, and opened by `cell_table::open_rtp_rows`: no
> Media Foundation row, so no AV1 on this track
> ([above](#with-cell_table-on-the-hello-the-pick-and-the-rtp-track-read-the-rows-fr-167-r10a)).
> What follows is the OFF arm, the default.

The RTP track is created with its codec before any encoder opens, and it cannot
take another codec's bitstream afterwards. Its opener, `open_for_codec`, knows
fewer encoders than the host advertises: **AV1 opens through Media Foundation
alone**, and an FFmpeg AV1 cell is for the DataChannel pumps. So a pick made from
`AgentCaps.codecs` bound a laptop with `av1_qsv` and no MF AV1 to a track nothing
could feed: `chosen_codec=av1`, `backend="noop"`, `bytes_written=0`, and a page
that read connected. All seven of that laptop's no-video sessions in a week went
this way.

The pick now waits for the transport (`session_codec`), and reads the cells
(`rtp_opener_opens`), never a legacy label.

```mermaid
flowchart TB
    T{"negotiated transport?"} -->|"data-channel-*"| BEST["the best common codec<br/>(pick_best_codec): the pump has its own<br/>cascade, the track is a placeholder"]
    T -->|"none: the RTP track"| H{"browser lists H.264,<br/>or lists nothing?"}
    H -->|yes| H264["H.264: every host opens it"]
    H -->|no| AV{"lists AV1, and a<br/>cell av1 × mf?"}
    AV -->|yes| AV1["AV1"]
    AV -->|no| HE{"lists H.265, and<br/>any hevc cell?"}
    HE -->|yes| H265["H.265"]
    HE -->|no| REF["H.264 stays: the offer has none,<br/>so rtp_track_unanswerable refuses it<br/>as no_common_codec"]
```

| Case | Bound to | Ends as |
|---|---|---|
| Browser lists H.264, whatever the host could also do | H.264 | a session |
| Browser without H.264, host with an MF AV1 cell | AV1 | a session |
| Browser without H.264, host with FFmpeg's AV1 only | H.264 | `no_common_codec`, at the offer |
| Browser with only VP8 or VP9 | H.264: on RTP the opener would put H.264 bytes on their track | `no_common_codec`, at the offer |
| The encoder opens as a Noop before anything painted (a cell proves an open at 480×270, not at this session's size; MF and OpenH264 both failing), after the auto-downscale has had its go | whatever was picked | `no_common_codec`, from the pump |
| A reopen opens as a Noop on a session that painted (a GPU reset, a size the MFT refuses) | unchanged | not ended: its codec opens, and the viewer's stall watchdog brings it back |

Why H.264 and not the most efficient codec the host can open: the viewer's RTP
fallback already assumes H.264, OpenH264 is proven at L4 p50 37 ms on this path,
and taking H.265 here means FFmpeg HEVC on the RTP pump, with an inline encode, a
synchronous QSV rebuild on a REMB move and a 64,800-frame GOP. A browser that
wants the efficient codecs gets them on the DataChannel transports.

⚠️ `no_common_codec` from the pump is slightly off in one case. The sentence the
viewer shows blames the browser, and on a host where every H.264 encoder failed
the browser is not at fault. It is the existing limit because a new one needs a
server roll and a viewer change first, and the case needs both MF and OpenH264 to
fail. What matters here is that the end is final and said once.

⚠️ `chosen_codec` on the `incoming session request` line is this pick, and an
RTP session reading `h264` on a host with AV1 cells is the design, not a
regression.

**The pump's end says first and closes after.** It goes through the signalling
loop's device-end arm, the road the person's Disconnect takes (`DeviceEnd::NoVideo`,
FR-27 P10): the hub tells the viewer, and the peer closes a second later. Closed
first, the viewer's control channel `onclose` reads a plain drop and it reconnects
into the same Noop, with a new consent prompt on a device that asks.

**H.264 has a size ceiling on the software rung.** openh264 opens at any size and
refuses every frame above 3840×2160 (`fit_for_software`), so the cascade cannot see
it. It lands there when nothing else takes the size: wider than MF H.264's 4096, or
Linux, where H.264 is always openh264. The encode error used to end the pump with
the page connected and black. Now the first open that lands there holds the
session's frames inside the ceiling for good (`rtp_frame_target`), whatever
`rc:resolution` says: the viewer's default `original` arrives after the one-shot
auto-downscale has run. A 5120×1440 screen codes at 3840×1080 at most.

### Hardware quirks the cascade routes around

| Hardware | Behaviour |
|---|---|
| NVIDIA RTX 5090 (Blackwell) | `ActivateObject` returns `0x8000FFFF` for the MF H.264/HEVC/AV1 MFTs — FFmpeg NVENC works, MF does not; the cascade lands there. AV1 has no MF alternative and is filtered from caps by the probe |
| Intel Iris Xe | MF HW MFT is async-only and stays async after the unlock, so the MF cascade skips it (no async pipeline is built) and falls through to Microsoft's software MFT; under Auto, OpenH264 replaces that (#3257). FFmpeg QSV (`hevc_qsv`, `vp9_qsv`, `av1_qsv`, `h264_qsv`) proven in the field; the **packed 4:4:4 (VUYX) open kills the media runtime** (`0xc0000005`, 0.4.84) — `hevc_qsv:yuv444` and `vp9_qsv:yuv444` stay denied until a driver survives it |
| AMD Raphael iGPU (VCN 3.1, `radeonsi`) | H.264 + HEVC encode through VAAPI, 4:2:0; **no VP9 or AV1 encode** — `No usable encoding entrypoint found for profile …` is the driver saying so, and the cascade falls through; the unfed-encoder flush above was found here |
| NVIDIA idle P-states | First seconds of a session encode at ~20 ms/frame until clocks ramp — `gpu_clock.rs` pins graphics clocks via NVML for exactly the session's lifetime. ⚠️ **Above 60 fps an encoder-only load still lets the driver drop to P5, and the memory clock with it** (neo16, RTX 5090 laptop: 810 of 14 001 MHz, NVENC 4.5 → 8.5 ms a frame). FR-119 P2b-16 locks the memory clock too, and engages by itself for an NVENC session above 60 (the default; `ROOMLERD_GPU_CLOCK_PIN=0` turns it off). An SCM worker runs as the person, so it leases the pin from the SYSTEM host (`win_service::gpu_pin_relay`) |
| NVIDIA GPUs with several NVENC engines | One engine encodes a frame whole: at 2560×1600 4:4:4 HEVC that is 7–8 ms on an RTX 5090 laptop GPU, too slow for a 120 fps period with the conversion in front of it. Above 60 fps, `hevc_nvenc` and `av1_nvenc` open with `split_encode_mode=forced`, which splits each picture into horizontal strips, one per engine, encoded as slices of one picture (FR-119 P2b-10, `throughput_options`). Measured there: 7.05 ms whole, 4.47 ms in the driver's two strips, 3.45 ms in three, at the same size and PSNR. It is a tier of its own above the low-latency one, so a driver that refuses it keeps `delay=0`. `h264_nvenc` has no such mode. Knob `nvenc_split` (`auto` · `off` · 2–4); an explicit count applies only on a GPU with that many engines, and encodes the frame whole otherwise |
| Windows 11 ACM / HDR desktops | Desktop Duplication hands out FP16 scRGB frames; `fp16.rs` converts scRGB→BGRA8 sRGB so capture doesn't fall back or ship corrupt stripes |
| WSL2 | `libcuda.so.1` is a stub: `hevc_nvenc` **dlopens successfully** and then SEGVs when `cuInit(0)` fails on a box without the NVIDIA driver — contained by the child process. With the driver, NVENC works. There is no VAAPI: no `/dev/dri`, and libva refuses `/dev/dxg` |
| Apple silicon | `h264/hevc_videotoolbox` open; `av1_videotoolbox` is in the table but not in the registry on current SDKs — measured, not assumed |

### Ending a Media Foundation encoder

`IMFActivate::ActivateObject` leaves the caller to end what it made, and releasing the pointers
does not end it. An MFT left activated keeps its device and its driver's threads until the process
exits. Nothing ended them until 2026-11-01: on a laptop with an AMD and an NVIDIA GPU every encoder
open lost **72 threads and 1,210 handles**, and a session opens one per resolution change. Fourteen
opens left 896 threads inside `amdxx64.dll`, AMD's D3D11 driver, in a worker with about 80 of its
own, and only a restart freed them.

`HwMftCandidate`'s `Drop` now calls `ShutdownObject` (`encode/mf/activate.rs:90`).

- ⚠️ **Candidates end when the cascade ends, never between adapters.** Until `ShutdownObject`,
  `ActivateObject` returns the same instance, which is why the second adapter's pass takes
  microseconds. Ending one between adapters would make the next adapter build a new instance, and
  so change what wins on every host with two GPUs.
- ⚠️ **The winner's activation moves into its pipeline**, in the field declared first
  (`encode/mf/sync_pipeline.rs:105`), so the MFT ends while its transform and device are still held.
- `cargo test -p roomlerd --lib --features mf-encoder -- --ignored closed_encoder` measures it. It
  needs a host's real drivers, so no CI lane runs it. It encodes after the cascade returns, because
  the cascade's own probe runs before the losers end. With `ROOMLERD_MF_SHUTDOWN=0` it fails the way
  the old code did, which is its positive control.
- About 3 handles per open remain, unattributed, and they had not levelled off after 40 opens.

### A hardware encoder whose call does not come back (#5115)

On 2026-12-22 a remote desktop froze for good on `hevc_qsv` at the 200 kbit/s floor. FFmpeg logged
`Invalid FrameType:0.` and the pump `send_frame failed: Invalid data found when processing input`.
The next encode call never returned: the encoder's thread took a whole core until the daemon
restarted, and the pump, which waited for it, kept the screen's fast capture from every later
session (`SeatBusy`).

**Where it spins**, read in FFmpeg n9.0.1 (`libavcodec/qsvenc.c`) and in Intel's open runtime
([`intel/vpl-gpu-rt`](https://github.com/intel/vpl-gpu-rt) at `539c5e78`). The Windows runtime is
closed, so its half is what fits the log, not a proof.

```mermaid
flowchart LR
  F["an encode fails in the runtime"] --> S["SyncOperation returns the error<br/>FFmpeg does not read it (:2664-2666)"]
  S --> T["the packet's type is still 0<br/>Invalid data (:2686-2688)"]
  F --> K["the failed frame's task is never freed<br/>at async_depth=1 it is the only one"]
  K --> B["the next frame reads<br/>MFX_WRN_DEVICE_BUSY for good"]
  B --> L["FFmpeg asks again with no bound (:2541-2545)<br/>its 500 us sleep is Sleep(0) in an MSVC build"]
```

A frame that the rate control dropped would carry its type, so type 0 is a failed encode. One
failure fits both this and rc.443's `av1_qsv`: a frame larger than the packet FFmpeg gives the
runtime, which is the rate buffer's size (50 KB at the 200 kbit/s floor). That is not proven.

**What the agent does.**

| Step | Where | What |
|---|---|---|
| The error is known by its type | `spends_the_encoder`, `encode/ffmpeg/encoder.rs` | `Invalid data` from any `*_qsv` encoder is an `EncoderSpent` error |
| The encoder gets nothing more | `FfmpegEncoder::spent` | no frame, and no flush at its drop: the flush takes the same loop |
| A new encoder at once | `EncodeErrorLadder::on_error`, `encode/mod.rs` | straight to the ladder's next rebuild, whose first frame is a key frame; the third such error in a row ends the pump. Every other error keeps rc.443's ladder |
| A wait with an end | `ANSWER_WITHIN`, `encode/thread.rs` | a hardware encoder's thread has 5 s to answer a command, and as long to end. Past it the thread is left behind, which is an `EncoderSpent` error too |

- ⚠️ **5 s stands between two numbers.** The longest healthy command holds an open, 2.9 s at the most
  measured. A pipeline silent for 10 s is evicted as a corpse, and the wait and the next open must
  both fit before that (a cell in `media_share.rs`).
- ⚠️ **Never join an encoder's thread with no bound.** The pump declares its capture before its
  encoder, so the encoder's drop runs first, and a join there held the capture for good.
- ⚠️ **A thread left behind keeps its encoder, its frame and, while the call spins, a core**, until the
  call returns or the daemon restarts. Ending a thread from outside would leave the runtime's locks
  taken. The log line is `#5115: the encoder did not answer in time`.
- A software encoder has no bound: a slow frame of libvpx is a slow frame.
- Not covered, because the encoder runs on the caller's own thread there: the RTP track's pump,
  `media_thread = false`, and the encode stage (`encode_stage`, off by default). The spent rule holds
  in all three.

### Reading RTP's reach (#3272)

`rc:session.stats` carries neither the transport nor the encoder, so how far the RTP path reaches,
and how it behaves, can only be read from `agent_logs`. `scripts/rtp-reach-read.cjs` does that, bounded
by construction, with no exec on any host. Its client runs outside the database's container, so
its memory never counts against mongod's limit
([production-mongo-reads.md](production-mongo-reads.md)):

```bash
scripts/prod-mongo-read.sh --mars --yes scripts/rtp-reach-read.cjs | grep -o 'OUT .*'
```

```mermaid
flowchart LR
    REQ["incoming session request<br/>browser_caps, chosen_codec,<br/>requested and negotiated transport"] --> JOIN["one line per RTP session"]
    HB["media pump heartbeat<br/>(the RTP pump's alone)<br/>backend, frames_empty, frames_encoded, bytes_written"] --> JOIN
    ROW["agents row<br/>ephemeral, video_cells"] --> JOIN
    JOIN --> TOT["totals: sessions, no-video,<br/>backends, empties/s,<br/>RTP H.264 on a hardware cell"]
```

| Read | What it answers |
|---|---|
| `OUT sessions N dc D rtp R agents A` | How much of the fleet's remote desktop runs on this path |
| `OUT no-video N` | Sessions that wrote no bytes: `backend=noop`, the failure #3245 ends. It should read **zero** once every host has the pick, and a session with a `limit` no longer reaches it |
| `OUT backends …` | Which encoder those sessions got |
| `OUT empties/s p50 … p90 … max …` | The spin #3272's waiting capture ends: about 90,000 a second before it, with a bar of 80 on the direct arm and 520 on scrap after it. The 7 days mix releases, so `OUT version V rtp N no-video M empties/s …` splits it. 0.4.197's first 8 sessions read p50 58, max 73 |
| `OUT rtp-h264-on-a-hardware-cell-not-ephemeral N` | The reach an H.264 hardware rung would have on this path. #3272 decided against building one, and more than 10 a week is what would reopen that |

**Baseline, the 7 days to 2026-11-01:** 730 sessions, 672 on a DataChannel and 58 on RTP (7.9 %), on
13 agents.

| RTP class | Sessions | Encoder |
|---|---|---|
| One host whose caps probe had collapsed, so every transport was gone (#3267) | 15 | Microsoft's H.264 MFT |
| Throwaway hosts with no hardware (5) | 19 | OpenH264 |
| A stale transport pick the agent dropped | 11 | **Noop AV1 × 7**, `hevc_qsv`, `hevc_vaapi`, OpenH264 |
| Explicit H.264 | 8 | OpenH264, Microsoft's H.264 MFT |
| Other | 5 | `hevc_*`, OpenH264 |

⚠️ **The host's facts are today's.** `ephemeral` and `h264hw` come from the agents row as it reads now,
not at the session, so a host whose probe has since recovered reads as having had its hardware cell.
Read `backend=` and the date beside them, and take the hardware count as a ceiling. A row that has
been reaped reads `?`.

⚠️ **`chosen=?` is a lost line, not a missing pick.** Before #3272 the idle flood overran the log
uploader, so a session's request line can be gone while its heartbeats landed. Counters are cumulative,
so its rates still hold.

⚠️ **`avg_capture_ms` changed meaning at the waiting capture**, so this read's history does not compare
across that release for capture time. Empties a second is what compares.

## The new cells (FR-77 P3b)

```mermaid
flowchart LR
    R[rc:session.request<br/>chroma_pref = yuv444] --> C{codec}
    C -- HEVC --> H["names_444(Hevc)<br/>hevc_nvenc → planar yuv444p, profile rext<br/>hevc_qsv / hevc_vaapi → packed VUYX (denylisted until their field test)"]
    C -- H.264 --> A["names_444(H264)<br/>h264_nvenc → yuv444p, profile high444p"]
    C -- VP9 --> V["names_444(Vp9)<br/>vp9_qsv → VUYX, profile1 · vp9_vaapi → VUYX (denylisted)"]
    H -- rejected --> H2[4:2:0 cascade,<br/>video-info says yuv420]
    A -- rejected --> A2[4:2:0 cascade,<br/>video-info says yuv420]
    V -- rejected --> V2[libvpx profile 1<br/>the software cell]
```

| Cell | Backend input | Browser decode | Auto-rank (explicit 4:4:4 only) |
|---|---|---|---|
| HEVC 4:4:4 | NVENC planar `yuv444p`, profile `rext`; QSV / VAAPI packed **VUYX**, profile `rext` — behind the denylist | hardware (Chrome ≥137 + NVIDIA, Intel Gen11+) | first: hardware on both ends |
| H.264 4:4:4 | NVENC planar `yuv444p`, profile `high444p` | software (`avc1.F4xxxx`, High 4:4:4 Predictive) | second |
| VP9 4:4:4 (hardware) | QSV / VAAPI packed **VUYX**, profile `profile1` — behind the denylist | software (`vp09.01`) | third |
| VP9 4:4:4 (software) | libvpx profile 1 | software | last — the only rung Sharper-on-Auto upgrades to |

**VUYX** is why the P1 probe's 4:4:4 open of `vp9_qsv` failed: FFmpeg n9's QSV
and VAAPI encoders list packed VUYX/XV30 and never planar 4:4:4. The pump keeps
dcv's BT.601 I444 planes and interleaves them into one packed plane (V, U, Y,
0xFF per pixel), so the packed path renders exactly as the planar one. The QSV
profile is set explicitly in the `base` option tier; a driver that rejects the
key falls to the defaults tier. **VP9 has no 4:2:0 fallback on a rejected 4:4:4
open** — the viewer configured its decoder for profile 1 and a VP9 profile
mismatch is a blank canvas, so the session dispatch probes the exact cell first
and runs libvpx when it cannot open. HEVC and H.264 fall back to 4:2:0 and report
the truth (`rc:video-info chroma`). The ceiling table has a chroma column:
`rate_factor_{h264,hevc,vp9}_444` (built-in 150 % on top of the codec factor for
a 4:4:4 cell; 4:2:0 is always 100).

## Hardware frames: VAAPI, D3D12, Vulkan (FR-77 P4, FR-78 P1)

NVENC, QSV and AMF open their own device behind the encoder and take software
frames. The three vendor-neutral backends take **hardware frames** from a pool
bound to a device, and `encode/ffmpeg/hwframes.rs` is the one module that owns
that for all of them — one `HwKind` per name suffix, the kind's candidate
devices opened lazily and kept for the process, one `Frames` shape, one upload.
**The open decides the device**: the encoder's whole configure-and-open runs
against the preferred device first and then the rest until one succeeds, and
the winner is remembered. Which device can run a codec is a per-codec,
per-driver fact — on the dev box Vulkan device 0 (the iGPU) has no
`VK_KHR_video_encode_queue` while the RTX does, and an RDNA2 iGPU opens HEVC
but not AV1 — so only the encoder's own open can answer it:

```mermaid
flowchart LR
    subgraph once["per kind — candidate devices, opened lazily and kept"]
        K{HwKind::of(name)} -- "_vaapi (Linux)" --> V["pinned vaapi_device,<br/>then /dev/dri/renderD128 … 135"]
        K -- "_d3d12va (Windows)" --> D["pinned d3d12_adapter,<br/>then DXGI adapters 0 … 3"]
        K -- "_vulkan (both)" --> W["pinned vulkan_device (index or name),<br/>then physical devices 0 … 3"]
        V & D & W --> O["open_on_some_device: preferred first,<br/>then the rest, until the encoder opens"]
    end
    subgraph enc["per encoder open — build_encoder"]
        F["hwframes::Frames — av_hwframe_ctx_alloc<br/>format = the kind's (VAAPI / D3D12 / VULKAN)<br/>sw_format NV12, or VUYX (VAAPI 4:4:4) / yuv444p (Vulkan 4:4:4)"] --> C[codec context: pix_fmt = the kind's,<br/>hw_frames_ctx = a ref to the pool]
    end
    subgraph frame["per frame — encode_sync"]
        S[software frame: dcv BGRA→NV12/VUYX/I444] --> U[av_hwframe_get_buffer + transfer_data<br/>+ copy_props (pts, forced I)] --> E[send_frame]
    end
    O --> F
```

D3D12 and Vulkan cost the host nothing it does not already have: FFmpeg
dlopens `d3d12.dll` / `vulkan-1.dll` / `libvulkan.so.1` itself, so a box without
a Vulkan loader or a D3D12 video driver loses those cells in one line per name
and keeps the daemon. D3D12 video encode is 4:2:0 only (NV12 / P010), so it is
never asked for 4:4:4; Vulkan HEVC lists 4:4:4 as runtime-decided and its cell
sits on the built-in denylist until a driver proves it. FFmpeg's d3d12va
encoders default to two B-frames — the pump sets `bf=0` on both new backends,
as a remote desktop cannot carry reordering delay — and the Vulkan tuning hints
(`tune=ull`, `usage=stream`) ride the tier-protected option group so a driver
that rejects them costs the knob, never the open.

### Who writes the padding (#4678)

An encoder codes whole blocks, so it reads more rows and columns than the picture
has. The stream's header hides them, and a viewer can still show a trace of them:
where its GPU makes the colour of the last visible row from that chroma row and the
next, hidden one, three parts to one. Zero is green in YUV, so padding that nobody
wrote drew a dark green line (0, 38, 0) under a black desktop, with a header that was
right. A viewer that cuts the picture out before it makes the colours shows nothing,
so a clean browser is no proof: read the hidden rows (`ffmpeg -flags2 +ignorecrop`).

| Encoder | The frame it is handed | Its padding is written by |
|---|---|---|
| `hevc_vaapi` | whole blocks, 64x16 | **us**, `padding::extend_edges`. FFmpeg 9.0.1 aligns to 8 rows and states 4 of the 12 for 900 rows, none for 1080, and Mesa's `radeonsi` reads what is not stated from the surface (`radeon_vcn_enc_hevc_get_session_param`) |
| `h264_vaapi` | the picture | the chip: FFmpeg states all of it, and `radeonsi` repeats the last row for as much as is stated. Read in a stream of that chip: its hidden rows are the last row |
| `av1_vaapi`, `vp9_vaapi` | the picture | the driver; no host with one was read |
| `*_qsv` from memory | the picture | FFmpeg, which repeats the edge in a copy of its own (`qsvenc_fill_padding_area`) |
| `*_qsv` on GPU frames (`zero_copy`, off by default) | a 16-aligned texture | ⚠️ nobody: `gpu_input.rs`'s converter writes the picture's rectangle and leaves the rest of the texture. By the source `h264_qsv` and `hevc_qsv` read those rows at 1080 lines; it was not read on a chip and is open |
| `*_nvenc`, `*_amf`, `*_videotoolbox`, `*_mf` | the picture, in memory or on the GPU | the vendor's runtime |
| `*_d3d12va`, `*_vulkan` | the picture | the driver: both are told the picture's size with the frame |
| openh264, libvpx | the picture | the library |

⚠️ Do not make every pool whole blocks. A D3D12 encoder takes its resolution from
the pool's size (`d3d12va_encode.c`, `ctx->resolution`) and a Vulkan one the coded
extent (`vulkan_encode.c`, `srcPictureResource`), so there it would change what is
coded, not what is hidden.

### VAAPI on Linux (FR-77 P4)

| Piece | Where | Note |
|---|---|---|
| FFmpeg | the Linux vendor asset `…-minimal-vaapi.tar.xz` | `--enable-vaapi` + `h264/hevc/av1/vp9_vaapi` (14 encoders verified); a new asset NAME because the tree's load-time needs changed |
| libva + libdrm | **bundled** — built into the vendor tree (libva 2.24.1, libdrm 2.4.134, both MIT), carried by the `.deb`'s ldd-fixpoint bundler; no `Depends` | `--enable-vaapi` makes `libva.so.2` a DT_NEEDED of libavutil, a LOAD-time need of the daemon; a `Depends: libva2` holds only where apt reaches a mirror, and the updater's offline `dpkg --install` replaces the binary before the dependency failure — a daemon that cannot start on its next restart. The bundled loader looks for drivers in the distros' `dri` dirs (`driverdir`, `LIBVA_DRIVERS_PATH` overrides) |
| the VA driver | the host's (`Suggests: mesa-va-drivers, intel-media-va-driver` — suggests, because Mesa's drags LLVM onto headless servers) | libva's one coupling to a driver is the `__vaDriverInit_1_<minor>` lookup, which walks DOWN from the loader's minor: the newest libva loads every older driver; a driver newer than the bundle fails to load (no VAAPI cells, not a crash) until the next re-vendor |
| the device | `vaapi::device()` — a `OnceLock` | pinned `vaapi_device` → `/dev/dri/renderD128`…`135` that exist; every encoder, probe and rebuild in the process uses the same node |
| options | `rc_mode=VBR` on `b:v` = the cap, HRD window, `profile=rext` for HEVC 4:4:4, `async_depth=1` (tier-protected) | no `qp`/`quality` on top of the driver's VBR; a forced I picture is an IDR in `vaapi_encode`. ⚠️ Measured on `h264_vaapi` (Raphael iGPU, 2026-11-02): one scroll delivered 10.7 Mbps under a cap of 2.55, 3.0 and 5.84 M alike, so that cap did not bound the bytes in this range ([FR-35](fr/FR-35-relay-ceiling-learns-the-pair.md#the-kill-switch-ab-2026-11-02)) |
| the visible picture (#4678) | `hevc_window::exact`, called by `drain_packets` for every packet of `hevc_vaapi` and of no other encoder (`agents/roomlerd/src/encode/ffmpeg/hevc_window.rs`) | an encoder codes whole blocks and its header says how much to hide. FFmpeg 9.0.1 hides what IT added (900 rows → 904). Mesa's `radeonsi` codes 64x16 (→ 912), writes 912 into the header and keeps FFmpeg's window, so 908 rows were shown, 8 of them green, and a click near the bottom landed up to 8 rows too high. A 1080-row desktop got no window at all. Mesa reports its alignment only when it was built against libva 2.21 or newer, and Ubuntu 24.04 has 2.20. The window is therefore written again from the coded size and the size asked for; a header that is right leaves byte for byte as it came. `hevc_vulkan` needs none of it: RADV widens the window itself |
| the padding (#4678) | `padding::input_size` and `padding::extend_edges` (`agents/roomlerd/src/encode/ffmpeg/padding.rs`) | hidden rows are still read: a viewer's GPU can make the last visible row's colour from that chroma row and the next one. `hevc_vaapi`'s frame pool is therefore whole blocks (64x16), and the frame it uploads repeats the picture's last column and row to its edges: [who writes the padding](#who-writes-the-padding-4678) |
| cells | `*_vaapi` after the vendor names, `hw: true` by construction | `hevc_vaapi:yuv444` and `vp9_vaapi:yuv444` on the built-in denylist until a driver proves the packed 4:4:4 open |

**The positive cell is AMD.** jupiter and zeus (Raphael iGPU, VCN 3.1, Mesa's
`radeonsi` from `mesa-va-drivers` 25.2.8, Ubuntu 24.04) advertise `hevc/vaapi` +
`h264/vaapi` in a 100 ms probe, and `roomlerd encoder-smoke --codec hevc` puts real
HEVC bytes through the pump (`vaapi: device opened /dev/dri/renderD128`). Intel
(iHD) has no fleet host yet, so its VAAPI cells are exactly as probe-gated as any
other unproven backend.

**WSL2 has no VAAPI for a daemon, measured.** A WSL2 distro has no `/dev/dri`
(kernel 6.6.87, FR-45 recorded the same on 2026-08-31); its GPU device is
`/dev/dxg`, a misc-major node (10:125), and libva's DRM display refuses it
with nothing but an `fstat` — `vainfo --display drm --device /dev/dxg` says
"Failed to a DRM display for the given device" even with
`LIBVA_DRIVER_NAME=d3d12` and Mesa's `d3d12_drv_video.so` installed. The
D3D12 VA driver is reachable only through a Wayland/X11 display, which a root
daemon on a headless host does not have. So the WSL sibling is the NEGATIVE
cell: the opener logs `no render node on this host` once and the NVENC cells
stay (WSL's libcuda is real).

**Never flush an encoder that never took a frame.** The 0.4.86 roll to jupiter
opened `hevc_vaapi` in the probe and the child died with SIGSEGV on every
start, so the host advertised no hardware at all. gdb: `FfmpegEncoder::drop` →
`send_eof` → `avcodec_send_frame(NULL)` → a NULL field load inside libavcodec's
VAAPI encoder, because no picture had ever been issued (the probe opens a cell
and drops it; `encoder-smoke`, which encodes ten frames first, passed on the
same host). The flush on drop is cosmetic — the drained packets go nowhere —
so it now runs only when `frame_count > 0`. Validated on jupiter before the
release by breaking on `send_eof` under gdb and returning without it: the child
then advertised `hevc/vaapi` and `h264/vaapi` and exited normally.

**A probe proves an open; only a session proves a cell.** FR-78 P3 ran one viewer
session per new cell (CORPLAP-3, jupiter, the dev box — the denylist steering each
session onto the cell under test). Six decoded cleanly; the dev box's `av1_vulkan`
opened, encoded, reported nothing wrong, and painted garbage under Chrome's
hardware AV1 decoder — under dav1d (`localStorage roomler-rc-decode-pref=software`)
it stalled outright. `encoder-smoke --name av1_vulkan --dump <file>` and the FFmpeg
CLI's decoders attributed it in one run: the stream is `SeqHdr · 240 B of padding ·
Frame · Frame …` with **no temporal-delimiter OBU**, which the AV1 spec puts at the
start of every temporal unit, every other AV1 encoder we ship writes (`av1_nvenc`:
`TD · SeqHdr · Frame · TD · Frame …`) and Chrome's decoders require; the same bytes
with `12 00` inserted before each unit decode 10/10. `FfmpegEncoder::drain_packets`
therefore prepends the delimiter to any AV1 packet whose first OBU is not one
(`with_av1_temporal_delimiter`, for every AV1 backend). That was necessary and not
sufficient: on the repaired build the session's keyframes decode and every changed
region smears — correct keyframes, corrupt inter frames — and the FFmpeg CLI's own
`av1_vulkan` on the same GPU (testsrc2, the `ivf` muxer inserting the delimiters
itself) produces frames dav1d refuses at the header (`Error parsing frame header`,
29 of 29) and libaom aborts on. An FFmpeg 9.0.1 / NVIDIA driver defect with no
roomler code in the loop, so the cell sits on the built-in denylist
(`av1_vulkan:yuv420`) until a driver or FFmpeg release decodes. The `--dump` flag
stays: a cell whose session looks wrong is attributed offline before anyone touches
the denylist, and the raw dump of a healthy build decodes as-is.

## GPU-resident frames: the input path (FR-118)

The input path is a third dimension of a cell, beside codec × backend and
chroma: an encoder takes its frames from CPU memory, as every cell did until
FR-118, or as textures on the capture's own GPU. The GPU form is **off by
default** (`zero_copy`; unset reads a built-in default list of cells, which
ships empty: [the default list](#the-default-list-fr-132-p2)), and three
families take it so far, all at 4:2:0:

- **QSV** (`hevc_qsv`, `av1_qsv`, `h264_qsv`) on the SystemContext DXGI arm, which is the arm every QSV host in
  the fleet captures through.
- **NVENC** (`hevc_nvenc`, `av1_nvenc`, `h264_nvenc`) on the WGC arm (FR-118 P3). On a hybrid laptop WGC's device
  moves to the NVIDIA adapter.
- **VideoToolbox** (`hevc_videotoolbox`, `h264_videotoolbox`) on macOS's display stream (FR-118 P5). The stream's
  IOSurface reaches VideoToolbox as a CVPixelBuffer over the same memory, and VideoToolbox converts the BGRA itself.

```mermaid
flowchart LR
  subgraph cpu["CPU input (every cell)"]
    A1[duplication surface] -->|"staging copy + Map<br/>(the readback, ~4 ms at 1920×1200)"| B1[BGRA in memory]
    B1 -->|dcv BGRA→NV12| C1[NV12 in memory]
    C1 -->|"send_frame: QSV copies and uploads it"| E1[QSV]
  end
  subgraph gpu["GPU input (zero_copy, a proven QSV cell)"]
    A2[duplication surface] -->|CopyResource| B2[pool texture, same device]
    B2 -->|"VideoProcessorBlt, BT.601 limited"| C2[NV12 texture]
    C2 -->|"CopySubresourceRegion:<br/>the picture, then its edge"| D2["QSV pool slice (16-aligned)"]
    D2 -->|AV_PIX_FMT_QSV| E2[QSV]
  end
  subgraph wgc["GPU input (zero_copy, a proven NVENC cell)"]
    A3["WGC frame, its device on the NVIDIA adapter<br/>(the OS copies across from the panel's)"] -->|CopySubresourceRegion| B3[pool texture, same device]
    B3 -->|"VideoProcessorBlt, BT.601 limited"| C3[NV12 texture]
    C3 -->|CopySubresourceRegion| D3[D3D11 pool slice]
    D3 -->|AV_PIX_FMT_D3D11| E3[NVENC]
  end
  subgraph vt["GPU input (zero_copy, a proven VideoToolbox cell)"]
    A4["display stream IOSurface (BGRA)"] -->|"Frame::into_surface:<br/>the use count moves with it"| B4[IoSurfaceFrame]
    B4 -->|"CVPixelBufferCreateWithIOSurface<br/>+ the BT.601 matrix attached"| C4[CVPixelBuffer, same memory]
    C4 -->|AV_PIX_FMT_VIDEOTOOLBOX| E4[VideoToolbox<br/>converts the BGRA]
  end
```

| Piece | What it is | Where |
|---|---|---|
| the switch | `zero_copy` (`ROOMLERD_ZERO_COPY`), read three ways since FR-132 P2: `on` = every proven cell, `off` = none, unset = the cells on the built-in default list, which ships empty ([below](#the-default-list-fr-132-p2)); a restart applies it. On a supervised Mac the root's value is handed to the GUI worker, which captures and encodes | `capture::zero_copy`, `capture::zero_copy_admits` (an encoder's open), `capture::zero_copy_capture` (a capture's open) |
| the denylist | `zero_copy_deny`, entries `name:gpu` (`none` = empty), read by the probe and at every encoder open; handed to a supervised Mac's GUI worker as the switch is. Pushable through remote config with `MANAGE_AGENTS` alone, the fleet's kill switch for a GPU-input cell ([FR-132](fr/FR-132-zero-copy-by-default.md) P1, [`remote-config.md`](remote-config.md) §6); the switch itself is not pushable | `encode::ffmpeg::gpu_hint::denied` |
| the GPU frame | `FrameData::Gpu`: a BGRA texture on the capture's device. On macOS, `FrameData::IoSurface`: the display stream's surface, its use count held until the last clone goes. A consumer that needs bytes reads either back, once | `agents/roomlerd/src/capture/gpu_frame.rs`, `agents/roomlerd/src/capture/iosurface_frame.rs` |
| the capture's adapter | the DXGI arm: the primary output's. WGC: the adapter of the first proven GPU-input cell's vendor, in the order every cascade opens backends (NVENC, QSV, AMF); with none proven, the default adapter. macOS: none, an IOSurface is not bound to a device | `capture::gpu_frame::capture_adapter` |
| the GPU input | QSV: a D3D11VA device context wrapping the capture's device, a QSV device derived from it, and a decoder-target frame pool. NVENC: the same D3D11VA context and an `AV_PIX_FMT_D3D11` NV12 pool, decoder-bound (the RTX 5090 refuses its NV12 array otherwise). VideoToolbox: no device at all; a CVPixelBuffer over the frame's IOSurface, or a pool buffer a frame in memory is copied into, as `AV_PIX_FMT_VIDEOTOOLBOX` | `agents/roomlerd/src/encode/ffmpeg/gpu_input.rs`, `agents/roomlerd/src/encode/ffmpeg/vt_input.rs` |
| the proof | the probe's `gpu` child opens each GPU form and encodes two frames through it; a session opens only a form the child proved | [The probe lifecycle](#the-probe-lifecycle) |

The session reports which form it opened and why, on the heartbeat as
`input_path` (`gpu` or `cpu`) and `input_reason`:

| `input_reason` | Meaning |
|---|---|
| `switch_off` | `zero_copy` is off: set, to anything but `on` |
| `default_off` | `zero_copy` is unset and this cell is not on the built-in default list (FR-132 P2): not on by default yet, which `switch_off` never means. An unset host read `switch_off` before 0.4.232, which carries P2 |
| `encode_failed` | this session's encoder kept failing on GPU frames, so it went on with CPU frames, and stays there to its end (#3141, [below](#when-the-gpu-form-keeps-failing)) |
| `encode_hung` | a thread of this daemon still hangs in this cell's GPU form, so every session opens the cell on CPU frames until that call returns or the daemon restarts (#3141, [below](#when-the-gpu-form-keeps-failing)) |
| `cpu_frames` | the capture delivered frames in memory: another arm, an FP16 desktop, a rotated output, a fallback. Never on a Mac: VideoToolbox's GPU form takes a frame in memory too, with one copy |
| `no_gpu_cell` | this encoder or chroma takes no GPU frames yet |
| `denied` | `zero_copy_deny` names it |
| `unproven` | the probe's `gpu` child did not prove this form on this host. On a device the SYSTEM arm's route across adapters lands its frames on (FR-135 R17), also when the `gpu-cross` child did not prove this cell's `cross_adapter` under the key that device carries: the warn line's `detail` reads `cross_adapter:<why>`, and the encoder reads that device's frames back for its life ([remote-control.md](remote-control.md#the-system-arms-route-across-adapters-fr-135-r17)). On a device B of FR-167 R5's two-device hand-off, also when this process's `gpu-shared` child did not prove this cell: `detail` reads `gpu_shared:<why>` (`not_asked`, `running`, `not_proven`, `failed`; [the `gpu-shared` phase](#the-gpu-shared-phase-a-cells-gpu-input-on-a-second-device-fr-167-r5)) |
| `adapter_mismatch` | the capture's device is on an adapter this backend cannot encode from: no QSV behind it, or not NVIDIA's for NVENC |
| `open_failed` | the GPU form failed to open, and the CPU form took over |

> [!WARNING]
> **A refusal never costs the picture.** The GPU form opens only on the
> capture's own device. Any refusal or failed open falls back to the CPU form,
> today's path, and a GPU frame from another device moves the encoder to that
> device.

- **The colour is the CPU path's.** The VideoProcessor converts with BT.601
  limited range, the matrix of the CPU path's conversion, so flipping the
  switch does not change the picture. In the field, on an Intel adapter,
  flat regions decode identically on both paths. On macOS VideoToolbox does
  the conversion, and it converts an unmarked BGRA buffer with BT.709, so
  every buffer carries the BT.601 matrix (the session's colour properties
  only tag the stream). Measured on an M5 Pro, the test bars then decode
  within 2 code values of the CPU path in every plane, against 21 unmarked
  ([FR-118 §5.8](fr/FR-118-gpu-resident-frames.md#58-p5--videotoolbox-takes-the-iosurface-as-built-2026-10-29)).
- **A QSV pool slice holds the picture's edge beyond the picture**
  (`SliceCopy`, `agents/roomlerd/src/encode/ffmpeg/gpu_input.rs`). FFmpeg makes
  the slices 16-aligned, so below 1080 or 1800 rows a slice has 8 more, which
  the stream's header hides. Hidden rows can still show: a viewer's GPU can make
  the colour of the last visible row from that chroma row and the next one, and
  zero is green in YUV (#4678 is the case seen, on `hevc_vaapi`). The converter
  writes the picture's rectangle only, so the copy into the slice repeats the
  last two rows and columns to the slice's edges. Two, because NV12 is copied by
  whole 2×2 chroma blocks. At 1200 or 1600 rows there is nothing to write. For a
  frame from memory FFmpeg does the same itself.
- **Measured** ([FR-118 §9.3](fr/FR-118-gpu-resident-frames.md#93-ac3s-pairs-2026-10-28),
  `av1_qsv` at 1920×1200 and 60 fps on a moving test pattern, 20-minute legs
  on, off, on): capture + encode fell from 14.70 to 12.30 ms per frame, and the
  worker's CPU from 15.9 to 10.6 ms per encoded frame, at the same bytes. The
  readback leaves the capture stage. `send_frame` grows by 1.9 ms, because it
  now waits for the GPU's conversion before QSV reads the surface. The pattern
  decodes identically on both paths.
- **Measured on a 2880×1800 laptop**
  ([FR-118 §9.10](fr/FR-118-gpu-resident-frames.md#910-ac4-the-slow-laptop-at-60-fps-2026-10-30),
  `av1_qsv` with 60 fps asked, the same pattern, the same arm): the encoded
  rate rose from 38 fps to the 60 fps target. With the switch off, the
  capture thread's 7.9 ms readback runs in series with a 17 ms encode stage,
  so a frame took 25 ms. With it on, a frame takes 16.61 ms, the period at
  60 fps. QSV's own `send_frame`, about 16 ms a frame on both paths, is what
  bounds this host now. The worker's CPU fell from 15.93 to 3.88 ms per
  encoded frame.
- **Measured on the WGC arm with NVENC**
  ([FR-118 §9.7](fr/FR-118-gpu-resident-frames.md#97-ac7-nvenc-on-the-wgc-arm-2026-10-29),
  `av1_nvenc` at 2560×1600 and 60 fps on the same pattern, a hybrid laptop with
  WGC's device on the RTX 5090, 20-minute legs on, off, on): readback + encode
  fell from 18.26 to 5.14 and 5.23 ms per frame, and the worker's CPU from 9.64
  to 3.18 and 3.09 ms per encoded frame. Here `send_frame` shrinks as well
  (11.05 → 5.1 ms), because NVENC no longer copies the frame to the GPU itself.
  WGC reads back off the pump's clock, so on this arm the comparison is
  readback + encode, not capture + encode. The pattern decodes identically on
  both paths.
- **Measured on macOS with VideoToolbox**
  ([FR-118 §9.9](fr/FR-118-gpu-resident-frames.md#99-ac7-videotoolbox-on-the-macbook-2026-10-29),
  `hevc_videotoolbox` at 3024×1964 on an M5 Pro, the same pattern, 20-minute
  legs on, off, on): the encode stage fell from 4.18 to 0.12 ms per frame,
  because the CPU conversion and FFmpeg's copy into VideoToolbox's buffer are
  gone, and the worker's CPU from 14.58 to 2.55 and 2.60 ms per encoded frame
  (126 % of a core to 22 %). The frame rate is the same on both paths (88 fps),
  so the surfaces the capture holds until VideoToolbox is done with them, out
  of the display stream's queue of 3, cost no frames. The scrap arm's capture
  stage waits for the stream's next frame, so capture + encode is the frame
  period on both paths, and the comparison is the encode stage and the CPU.
  The pattern decodes within 2 code values of the CPU path.
- **WGC across adapters.** On a hybrid laptop whose panel is driven by the
  iGPU, WGC's device and the dGPU's encoder sit on different adapters. Measured
  on such a laptop
  ([FR-118 §9.4](fr/FR-118-gpu-resident-frames.md#94-wgc-across-adapters-for-p3-2026-10-28)):
  giving WGC's device the encoder's adapter lets the OS copy each frame across
  for 0.3–0.6 ms at the median, with no frame lost and no CPU spent. So that is
  the adapter P3 uses, and NVENC takes the frame on its own GPU
  ([FR-118 §5.6](fr/FR-118-gpu-resident-frames.md#56-p3--the-wgc-arm-hands-nvenc-its-frames-as-built-2026-10-28)).
- **The SYSTEM arm across adapters** (FR-135 R17). A SYSTEM worker captures by
  DXGI duplication, whose frames are on the panel's adapter, and runs no WGC. On a
  host whose panel adapter has no GPU-input cell beside a proven NVENC cell,
  `cross_adapter` lands each frame on NVENC's device through both adapters' D3D12
  COPY queues, where the `gpu-cross` proof passed
  ([remote-control.md](remote-control.md#the-system-arms-route-across-adapters-fr-135-r17)).
- **One vendor per capture.** WGC's adapter is chosen once, from the proven
  forms, because a capture opens before the session's encoder exists. On a host
  with both NVENC and QSV, a codec NVENC lacks opens on QSV on the other adapter
  and reads `adapter_mismatch`: CPU frames, the picture unchanged.
- **Field-verified and released:** the QSV cell on the DXGI arm (0.4.181,
  [FR-118 §9.3](fr/FR-118-gpu-resident-frames.md#93-ac3s-pairs-2026-10-28);
  at 2880×1800 on 0.4.187,
  [§9.10](fr/FR-118-gpu-resident-frames.md#910-ac4-the-slow-laptop-at-60-fps-2026-10-30)),
  the NVENC cell on the WGC arm (0.4.183,
  [FR-118 §9.7](fr/FR-118-gpu-resident-frames.md#97-ac7-nvenc-on-the-wgc-arm-2026-10-29))
  and the VideoToolbox cells on macOS (0.4.187,
  [FR-118 §9.9](fr/FR-118-gpu-resident-frames.md#99-ac7-videotoolbox-on-the-macbook-2026-10-29);
  as built:
  [§5.8](fr/FR-118-gpu-resident-frames.md#58-p5--videotoolbox-takes-the-iosurface-as-built-2026-10-29)).
  On a Mac `input_path=gpu` means VideoToolbox converts the BGRA, for a frame
  in memory as well (the 2× CPU downscale's), which is copied once into a pool
  buffer first.
- **Not built:** AMF — the measurement above
  ([FR-118 §9.4](fr/FR-118-gpu-resident-frames.md#94-wgc-across-adapters-for-p3-2026-10-28))
  made its route unnecessary on the hybrid host, so an AMD-only host's AMF cells
  stay on CPU frames until one needs them — and VAAPI (Linux), deferred with its
  measurement: its conversion and upload are 1.2 ms of a 4.1 ms encode stage, on
  the one 1600×900 virtual desktop that runs it (FR-118 open decision 6).

### When the GPU form keeps failing

A GPU form can also open well and fail later, on a frame. The pump's error
ladder (`EncodeErrorLadder`, `encode/mod.rs`) then builds a new encoder at the
third error in a row, or at once for an encoder that gave no answer. A new
encoder in the same form would fail the same way, the pump would end at the
ninth error, and the viewer's next session would begin again. So the ladder's
first rebuild gives the GPU form up:

```mermaid
flowchart TD
  A["the encoder runs on GPU frames"] --> B{"3 errors in a row,<br/>or no answer"}
  B -->|no| A
  B -->|yes| C["the session's record: gave way<br/>(encode/gpu_form.rs)"]
  C --> D["the next encoder opens on CPU frames,<br/>input_reason = encode_failed"]
  D --> E["the capture goes on with GPU frames;<br/>the encoder reads them back"]
```

- **One record per session** (`GpuForm`), shared by the ladder and every
  encoder that the DataChannel pump or the encode stage builds for the session. The
  RTP pump opens without a record, and ends at its first encode error as before.
  A session that never ran a GPU form has nothing to give up, and its ladder is
  as before.
- **It holds to the session's end.** A good frame clears the ladder's counts,
  never the record, and a background replacement that opened on GPU frames is
  refused. The next session tries the GPU form again.
- **It costs that session a readback a frame**, and a capture that polls. The
  picture goes on.
- **An encoder that takes frames and gives nothing** raises no error, so the
  ladder never hears of it. The key-frame fallback rebuilds it after 6.5 s
  (`KEYFRAME_FORCE_REBUILD_AFTER`). If no packet at all came out since its open,
  that rebuild gives the GPU form up too. An encoder that did give packets only
  ignored the forced key frame, and keeps its form.

**A hang outlives its session.** A thread left behind (#5115,
[above](#a-hardware-encoder-whose-call-does-not-come-back-5115)) keeps a core and
its frame pool until its call returns. If each new session tried the GPU form
again, each would leave one more. So the process keeps count
(`gpu_form::StuckThread`): while a thread hangs in a cell's GPU form, every open
of that cell in the daemon takes CPU frames, with the reason `encode_hung`. (The
probe opens in child processes and is bounded by its own deadline.)

| | `encode_failed` | `encode_hung` |
|---|---|---|
| set by | errors, a hang or silence in this session | a thread left behind in this cell's GPU form |
| holds for | the session | the whole process, this cell only |
| ends | with the session | when the call returns and the thread ends, or at a restart |
| log | the ladder's rebuild line | `this encoder hangs on GPU frames`, and `the call that hung on GPU frames came back` |

- **It is not for good**, because a thread can be given up by mistake: a laptop
  that slept in the middle of a call reads as 5 s without an answer. When that
  call returns, the cell takes GPU frames again from the next open.
- ⚠️ **Not covered: an open that itself hangs.** The pump opens an encoder on a
  blocking thread with no bound, and the encoder's own thread starts after that.
  A session on its way into a hanging open waits as it did before. Two things
  stand in front of it: the probe's child, which has a deadline, opened the same
  form on this host before any session may, and a hang in the reopen for a new
  capture device is a command to the encoder's thread, so it counts.

### The default list (FR-132 P2)

`zero_copy` reads three ways, as its config key already did (`kind: "tribool"`),
so that a cell can be on by default without a host setting anything
([FR-132 §3c](fr/FR-132-zero-copy-by-default.md#3c-a-default-per-cell-p2)):

| `zero_copy` | A GPU-input open (the probe's candidates, a session's encoder) | A capture, at its open | A CPU-frame session reports |
|---|---|---|---|
| `on` (`1`, `true`, `yes`, `on`) | every cell the probe proved, as FR-118 built it | GPU frames | the gate that refused it |
| unset (absent, or blank) | only a cell on the built-in default list | GPU frames only when a proven cell of the backend its frames go to is listed | `default_off` for an unlisted cell |
| `off` (any other value) | none | CPU frames | `switch_off` |

```mermaid
flowchart TD
  A["a GPU-input open:<br/>the probe's candidates, a session's encoder"] --> B{zero_copy}
  B -->|off| C[CPU frames: switch_off]
  B -->|unset| D{"the cell on<br/>DEFAULT_CELLS?"}
  D -->|no| F[CPU frames: default_off]
  D -->|yes| E
  B -->|on| E{"a GPU frame, a GPU cell,<br/>not in zero_copy_deny, proven,<br/>a pool on its adapter?"}
  E -->|no| G["CPU frames: encode_failed, encode_hung, cpu_frames,<br/>no_gpu_cell, denied, unproven, adapter_mismatch, open_failed"]
  E -->|yes| H[GPU frames]
```

- **The list ships empty** (`capture::DEFAULT_CELLS`), so an unset host takes CPU
  frames exactly as an `off` host does: the same capture, the same input form,
  the same cell, the same bytes. Only the reason differs. Tests pin that at both
  entry points, the probe's candidates (`the_gpu_phase_tries_only_what_a_session_may_open`)
  and a session's open
  (`with_the_list_empty_an_unset_switch_opens_as_off_and_reads_default_off`), and
  for the capture (`unset_the_capture_delivers_gpu_frames_only_for_a_listed_cell`).
  Their twins with cells on a test's own list are AC4's other cells:
  `unset_the_gpu_phase_tries_the_listed_cells_and_no_other` and
  `with_a_list_an_unset_switch_opens_a_listed_cell_as_on_does`.
- **A listed cell is held to everything a cell turned on by hand is held to.**
  The probe's `gpu` child proves it first, `zero_copy_deny` wins over the list,
  and the adapter rule applies. The list replaces the switch's gate and nothing
  after it.
- **The capture decides at its open, before the session's cell is known.** With
  the switch unset it delivers GPU frames only when a proven GPU-input cell of
  the backend its frames go to is on the list. On Windows that backend is the
  first one, in the cascades' order (NVENC, QSV, AMF), with a proven cell: the
  one WGC opens its device for (`gpu_frame::preferred_cells`), and the DXGI arm
  reads the same rule. On macOS it is VideoToolbox. An encoder on an unlisted
  cell then reads such a frame back through `Frame::cpu()`, the bytes the CPU
  path reads, and reports `default_off`. A listed cell of another backend reads
  `cpu_frames` while none of that first backend's cells is listed.
- **A fleet read counts both reasons.** Until 0.4.232, which carries P2, an
  unset host read `switch_off`; from it an unset host reads `default_off`, and
  only a host set to `off` reads `switch_off`. A week that spans that release
  (FR-132 §3d's canary and fleet weeks, or a read like AC1's) counts `switch_off`
  and `default_off` together as "the switch kept this session off GPU input".
- **Each flip is recorded here**, in the release that puts a cell on the list:
  FR-132 P3–P5, each after a clean canary week of that cell's own. `hevc_qsv`
  and `h264_qsv` stay off the list until FR-132's decision 9 says otherwise.

| Since | `DEFAULT_CELLS` | Why |
|---|---|---|
| FR-132 P2 (0.4.232) | empty | the three-valued reading and `default_off` ship first; no cell has had its canary week |

## Colour: one conversion, and the description that names it (FR-130)

Every converter in the agent produces **BT.601 YUV at limited range**: the CPU converters
(`agents/roomlerd/src/encode/color.rs`), the D3D11 VideoProcessor of the GPU input path (above), and
VideoToolbox, whose input is marked with the BT.601 matrix (FR-118 P5). Until
[FR-130](fr/FR-130-colours-decode-true.md) no encoder said so. Chrome decodes an HD picture that says
nothing as BT.709, so the greys came out exact and every saturated colour shifted: magenta 191/0/191
arrived as 205/30/197 (#3049).

```mermaid
flowchart LR
    CAP["captured BGRA"] -->|"BT.601, limited range<br/>(every converter)"| YUV["YUV"]
    YUV --> ENC["encoder"]
    ENC -->|"lever 1 (P1): set S in the bitstream<br/>color_description, default on"| BS["SPS VUI · AV1 color_config<br/>· VP9 header · MF attributes"]
    BS --> V["&lt;video&gt; (RTP)<br/>reads the bitstream"]
    BS --> W["WebCodecs workers<br/>(the data channel)"]
    P2["lever 2 (P2): configure({colorSpace: set S})<br/>roomler-rc-colorspace"] -.->|"overrides the bitstream"| W
    V --> RGB["RGB as captured"]
    W --> RGB
```

**The description** is FR-130's set S, defined once (`agents/roomlerd/src/encode/color_desc.rs:82`):
- the SMPTE 170M matrix (BT.601's coefficients, H.273 code 6);
- limited range;
- the BT.709 primaries and sRGB transfer of the desktop the pixels came from.

The matrix and the range are what every converter produces, and a compile-time assertion keeps them that
way. The primaries and the transfer describe the content. In Chrome, sets A (SMPTE 170M for all three), B
(BT.709 primaries and transfer) and S decode identically. S is the truthful one for a player that
colour-manages by primaries and transfer (FR-130 §2.5).

| Family | Where it is written | What the bitstream carries (read on neo16 in P1, and in the field in P3) |
|---|---|---|
| FFmpeg, every backend | the codec context's four fields in `build_encoder` (`agents/roomlerd/src/encode/ffmpeg/encoder.rs:2086`), before the open, for every cell, rebuild, probe, recording and GPU form | NVENC, D3D12 and Vulkan: set S exactly (H.264, HEVC and AV1; NVENC 4:4:4 too). QSV (AV1, H.264) and VideoToolbox (HEVC, H.264): set S, as Chrome's decoder reads it in the field when it is told nothing. `hevc_amf`: S's values, with the matrix under code 5 (BT.470 BG, the same coefficients). `h264_amf`: matrix 2 (unspecified), AMD's runtime's choice. `vp9_qsv`, `vp9_vaapi`: nothing, because FFmpeg 9.0.1 cannot tag VP9 there. VAAPI: not yet read |
| Media Foundation | `MF_MT_YUV_MATRIX`, `MF_MT_VIDEO_NOMINAL_RANGE`, `MF_MT_VIDEO_PRIMARIES` and `MF_MT_TRANSFER_FUNCTION` on both media types (`agents/roomlerd/src/encode/mf/sync_pipeline.rs:619`), and again on the renegotiated output type | Microsoft's H.264 and HEVC encoders ignore the attributes and write no description. NVIDIA's and AMD's MF encoders did not open on neo16, so they are unread |
| openh264, live | the SPS VUI (`agents/roomlerd/src/encode/openh264_backend.rs:116`) | set S |
| libvpx VP9 | `VP9E_SET_COLOR_SPACE` and `VP9E_SET_COLOR_RANGE` (`agents/roomlerd/src/encode/libvpx.rs:534`) | SMPTE 170M at studio range. VP9's header has no primaries or transfer field, and Chrome's WebCodecs ignores its colour space anyway |
| openh264, recording | its own VUI and the MP4 `colr` box, unchanged since FR-85 | SMPTE 170M at limited range |

A vendor runtime that refuses the description opens the encoder without it rather than failing the open.
While the switch is on, the hello says `color-described` (`agents/roomlerd/src/encode/caps.rs:4048`).

**Which lever reaches which path:**

| Viewer path | Decodes true through | Notes |
|---|---|---|
| Data channel, VP9 (4:2:0 and 4:4:4) | lever 2 only | Chrome's WebCodecs ignores VP9's in-band colour space (FR-130 §2.5) |
| Data channel, H.264, HEVC and AV1 | lever 2, and lever 1 where the encoder writes it | either alone decodes true, and together they agree |
| RTP `<video>` | lever 1 only | lever 2 cannot reach it. Microsoft's MF H.264 and `h264_amf` still decode as BT.709 here (FR-130 open decision 6: accepted for now) |
| a recording | lever 1 (FFmpeg-encoded) or the recorder's own openh264 VUI | the MP4's `colr` box says BT.601 limited whatever the switch says, and Chrome's `<video>` reads it: a recording made with the switch off plays true too (FR-130 §8). Lever 1 makes the elementary stream describe itself |

Read in the field on agent 0.4.188 ([FR-130 §8](fr/FR-130-colours-decode-true.md#8-field-verification-log)):
lever 1 alone decodes `<video>` true from live openh264, and VP9 on the data channel decodes true through lever 2
only, with or without the description in its header. From NVENC, QSV and VideoToolbox, H.264, HEVC and AV1 decode
true on the data channel from the encoder's own description alone (read on blit), and HEVC and AV1 also with both
levers, on blit and FSR. H.264 on `<video>` comes from the RTP track's own
cascade, Media Foundation and then openh264, never from FFmpeg. From openh264 it decodes true; from Microsoft's
software MF it still shifts (open decision 6).

**The switches.**
- `color_description` turns lever 1 off on a device (*Configuration*, below). Since FR-130 P1b it can be
  pushed through remote config ([remote-config.md](remote-config.md)). A push lands at the device's next
  connect and applies at the restart after that.
- `roomler-rc-colorspace=off` turns lever 2 off in one browser
  ([remote-control.md §18.6.2](remote-control.md#1862-the-decoder-is-told-the-colour-space-fr-130-p2)).

⚠️ A colour-managed capture is a different effect. On a wide-gamut panel the compositor hands the capture
pixels that already differ from the page's CSS, and both input paths capture the same pixels. Compare a
decoded picture with the pixels as captured (`roomlerd capture-smoke --dump`, a P6 PPM), not with the
source's CSS values.

## Configuration

| Key (config.toml / `roomler config set`) | Env | Default | What |
|---|---|---|---|
| `encoder_preference` | `ROOMLERD_ENCODER` (CLI `--encoder` wins) | `auto` | `auto` · `hardware` · `software` |
| `encoder_cells_deny` | `ROOMLERD_ENCODER_CELLS_DENY` | the built-in list | `name:chroma` cells never opened nor advertised; `none` = deny nothing; a cell the probe learned stays denied on top of it; pushable through remote config (`MANAGE_AGENTS`), `needs_restart`. On a supervised Mac the session's encoders open in the GUI worker, which reads the person's config, so the root's effective value is handed to it at spawn (FR-43, `WORKER_ENV_FORWARD`, from 0.4.155); before that a root-side deny bound the probe and the hello but not the worker's sessions |
| `caps_cache` | `ROOMLERD_CAPS_CACHE` | on | the probe cache (read and write) |
| `caps_learn_deny` | `ROOMLERD_CAPS_LEARN_DENY` | on | a dead `base` child costs the cell it died in ([above](#a-dead-child-costs-the-cell-it-died-in)); off = one child, and its death means no hardware. A change is a knob change, so the next start re-probes. Not pushable through remote config |
| `caps_probe_retry` | `ROOMLERD_CAPS_PROBE_RETRY` | on | a first answer short of time gets more tries by itself, with no restart ([above](#a-host-that-ran-out-of-time-gets-another-try)); off = no try, so it stands until the next start, and the word `probe-short` is not said. That is all it turns off: a stuck child's Media Foundation deny and the `444` and `gpu` answers that stand however their child ended answer to `caps_learn_deny`. Read at the start and again before each try. Not pushable through remote config |
| `zero_copy` | `ROOMLERD_ZERO_COPY` | unset: the built-in default list, empty, so off | `on` = every proven cell, `off` = none, unset = the cells on the built-in default list (FR-132 P2, [the default list](#the-default-list-fr-132-p2)). GPU-resident frames: the SystemContext DXGI arm and the WGC arm keep frames on the GPU, and a proven QSV or NVENC cell takes them (an RTP pump's SystemContext capture stays on the CPU path, because it waits: [remote-control.md §5.1g](remote-control.md#51g-the-capture-waits-3272)); on macOS the display stream's IOSurfaces go to a proven VideoToolbox cell ([above](#gpu-resident-frames-the-input-path-fr-118)). On a supervised Mac the root's value is handed to the GUI worker at spawn (`WORKER_ENV_FORWARD`, from FR-118 P5) |
| `zero_copy_deny` | `ROOMLERD_ZERO_COPY_DENY` | unset | `name:gpu` GPU-input forms never opened, by the probe or a session; `none` = deny nothing. Handed to a supervised Mac's GUI worker as `zero_copy` is. Pushable through remote config (`MANAGE_AGENTS`), `needs_restart`, passed on unread like the other denylists; a blank push clears it (FR-132 P1, [remote-config.md](remote-config.md)). `zero_copy` itself is not pushable |
| `color_description` | `ROOMLERD_COLOR_DESCRIPTION` | on | every encoder writes the colour description its input was converted with (BT.601 matrix, BT.709 primaries, sRGB transfer, limited range: `encode::color_desc::DESCRIPTION`, [FR-130](fr/FR-130-colours-decode-true.md)), and the hello says `color-described`; `false` writes the undescribed stream of earlier agents. Read at every encoder open, so a restart applies it; the probe and recorder children, a hand-run `roomlerd record`, `encoder-smoke` and the recording editor's `media export` follow it (the export reads the config file only where the person running it can read it), and a supervised Mac's GUI worker gets the root's value (`WORKER_ENV_FORWARD`). Pushable through remote config (`MANAGE_AGENTS`), `needs_restart`: a push of `off` or `on` sets it, and a blank one clears it back to on (FR-130 P1b, [remote-config.md](remote-config.md)). Not every encoder can carry it: `vp9_qsv` and `vp9_vaapi` (FFmpeg writes none), Microsoft's MF encoders (they ignore the attributes), and `h264_amf`'s matrix (AMD's H.264 runtime writes 2) |
| `qsv_rate_mode` | `ROOMLERD_QSV_RATE_MODE` | `cbr` | FR-148 P2: `qvbr` opens an HEVC or H.264 QSV session encoder off constant bitrate, at QVBR with its target at 0.9 × the cap ([below](#qsv-off-constant-bitrate-fr-148-p2)). A driver that refuses it opens at `cbr`, and the log says so. `vp9_qsv`, `av1_qsv` and recordings stay at `cbr`. Read at every encoder open, so a restart applies a change in the config; the probe child follows it. This device only: not pushable through remote config (FR-132 decision 1) |
| `vaapi_device` | `ROOMLERD_VAAPI_DEVICE` | unset | pin the render node; unset = `/dev/dri/renderD128`…`135` in order |
| `d3d12_adapter` | `ROOMLERD_D3D12_ADAPTER` | unset | pin the DXGI adapter index for D3D12 video encode (Windows); unset = adapters `0`…`3` in order |
| `vulkan_device` | `ROOMLERD_VULKAN_DEVICE` | unset | pin the Vulkan physical device by index or name; unset = the loader's default |
| `rate_factor_{h264,hevc,vp9}_444` | `ROOMLERD_RATE_FACTOR_<CODEC>_444` | 150 | the 4:4:4 ceiling factor (%), 50–400 |
| — | `ROOMLERD_HW_AUTO=0` | — | `auto` becomes software-first |
| — | `ROOMLERD_RTP_CAPTURE_WAIT=0` | — | a kill switch, not a setting: the RTP pump's capture no longer waits or floors an empty, its GDI arm no longer holds to the target, and its open no longer waits for a taken seat ([remote-control.md §5.1g](remote-control.md#51g-the-capture-waits-3272)). Read once per pump, environment only. It cannot bring back the reopen #3272 removed |
| `rc_media_canary` holding `capture_wait` | — | unset: off | FR-135 R4a, temporary: the two DataChannel pumps wait in the capture as the RTP pump does, and no longer sleep on an empty ([remote-control.md §5.1g](remote-control.md#the-datachannel-pumps-wait-behind-capture_wait-fr-135-r4a)). This device only and live at the next session. A Mac and a session on GPU frames (`zero_copy`) keep their sleeps. A pushed `rc_media_legacy` holding `capture_wait` sends a session back. It goes with [#3275](https://github.com/gjovanov/roomler-ai/issues/3275)'s delete |
| `rc_media_canary` holding `capture_wait,capture_stage` | — | unset: off | FR-135 R4b, temporary: the FFmpeg DataChannel pump's capture runs on a thread of its own, and the pump encodes the newest frame it hands over ([remote-control.md §5.1g](remote-control.md#the-ffmpeg-datachannel-pump-captures-on-a-stage-behind-capture_stage-fr-135-r4b)). This device only and live at the next session. `capture_stage` without `capture_wait` is refused. A session that keeps its sleeps under `capture_wait` never enters the stage. A pushed `rc_media_legacy` holding either name sends a session back. It goes with [#4769](https://github.com/gjovanov/roomler-ai/issues/4769)'s delete |
| — | `ROOMLERD_MF_SHUTDOWN=0` | — | a kill switch, not a setting: Media Foundation encoders are released without being ended, which [leaks their threads](#ending-a-media-foundation-encoder) |
| — | `ROOMLERD_USE_FFMPEG=0` | — | no FFmpeg backends at all |
| — | `ROOMLERD_DC_H264=0` | — | no H.264-over-DataChannel advertisement (its cells are then not probed either) |
| — | `LIBVA_DRIVERS_PATH` | the distros' `dri` dirs | where the bundled libva looks for the host's VA driver |

## Capture backends

Cascade (first that works wins): synthetic (CI, env-gated) → **SystemContext**
(service worker on Windows — adapter-bound DXGI that picks the adapter *owning the
primary output*, fixing Optimus hybrid GPUs, with a GDI `BitBlt` fallback after
three consecutive hard errors) → **Windows.Graphics.Capture** (hardware cursor,
dirty regions on Win11) → **DRM/KMS** (Linux, opt-in `ROOMLERD_DRM_CAPTURE=1` —
the scanout plane below the compositor, FR-36) → **the desktop portal** (Linux,
opt-in `ROOMLERD_PORTAL_CAPTURE=1` — a privilege-dropped `portal-helper` in the
user's session feeding PipeWire frames over a pipe, FR-45; with
`ROOMLERD_MUTTER_CAPTURE=1` the same helper takes them from
`org.gnome.Mutter.ScreenCast` instead, unattended; a per-user install in its own
Wayland session with no key set switches mutter, else the portal, on by itself,
FR-93 P2) → **scrap** (DXGI duplication
/ X11 XShm + XDamage / CoreGraphics) → noop carrying the reason (FR-80). The
Linux arms, their selection order and the **attended-only** rule of the portal
are [`linux-capture.md`](linux-capture.md). A `DownscalePolicy` box-filters very
large desktops (>~3.5 Mpx) before encode. Cursor shapes ride a dedicated channel
and render viewer-side.

With multiple concurrent viewers of one host, DC sessions with an identical
profile (transport × codec × chroma) **share one capture + one encoder**
(`media_share.rs`) — followers tap the owner's stream instead of doubling GPU
cost and DXGI duplication seats.

## Rate control

Two independent regimes:

**RTP track** — standard congestion feedback: RTCP **REMB** × 0.85 safety factor
with ±15 % hysteresis, floored at the minimum bitrate.

**DataChannel paths** — no REMB exists, so four cooperating controllers
(`encode/{aimd,viewer_rate,encode_pressure,rate_profile}.rs`):

```mermaid
flowchart LR
    OCC["send-channel occupancy"] --> AIMD["AIMD<br/>×0.85 on pressure ≤1/500 ms<br/>additive increase after settle"]
    STAT["viewer rc:decodestat<br/>{fps, struggling}"] --> VR["decode-rate governor<br/>fps cap → frame-skip divisor"]
    EMS["sender avg_encode_ms"] --> EP["encode-pressure<br/>scales maxrate (floor 0.4)"]
    FLIP["transport flips<br/>relay ⇄ direct"] --> RP["rate profile<br/>debounced encoder rebuild<br/>+ codec-aware ceilings"]
    AIMD & VR & EP & RP --> TGT["effective bitrate / fps target"]
    TGT --> E["encoder set_bitrate / skip"]
```

- Bitrate clamps: 1.5–40 Mbps; initial target ≈ `w·h·fps·0.20` bits.
- Relayed (TURN) sessions are capped (~3 Mbps, 1280 px long edge) **unless** the
  relay is loopback/mesh-local — the agent hosts its own loopback TURN server, so
  "relayed" via localhost stays uncapped.
- The viewer's priority dial (balanced / sharper / smoother) trades resolution
  caps against fluidity; H.264 gets a ~150 % bitrate ceiling relative to
  HEVC/AV1 plus a sharper CQ bias to compensate for the older codec; a 4:4:4
  cell gets its chroma factor on top.
- A confirmed relay⇄direct transport flip rebuilds capture+encoder on a debounce
  (2 consecutive confirmations, 60 s cooldown) so the profile matches the path.
  The full picture is [`rate-control.md`](rate-control.md).
- How a backend takes a bitrate move (`resolve_rate_mode`): NVENC in place
  (the FR-62 patch removes the IDR it used to force), QSV in place behind the
  `inplace_rate` flag, everything else — AMF, VideoToolbox, VAAPI, D3D12,
  Vulkan — **rebuilds** the encoder on a coarsened ladder. D3D12 and Vulkan are
  measured (FR-78 P2, the A0 ladder on the dev box): every rung forced an IDR,
  42–77 ms per apply. `encoder-smoke --reconfigure-sweep --name <encoder>` is
  the read for any host. The per-backend cost table, the counters and the sweep's
  verdict are the next section.

### A rate move, per backend (FR-62)

What a rate move costs decided the shape of the rate-control code: nine of its
heuristics exist only to ration that cost
([FR-62](fr/FR-62-encoder-rate-changes-without-an-idr.md)). The pump hands every
AIMD target to `FfmpegEncoder::set_bitrate`
(`agents/roomlerd/src/encode/ffmpeg/encoder.rs:3298`), which snaps it to the
session's ladder first and returns when the rung is the one already running: today's,
100 k … 25 M (`encode/aimd.rs:510`, `coarsen_bitrate` at `:530`), or on a session whose
`high_refresh` path is on, the same rungs and eight more up to 160 M (`Ladder`,
`aimd.rs:580`; FR-135 R12, [remote-control.md §5.4](remote-control.md#the-rate-above-25-m-and-videotoolboxs-low-delay-fr-135-r12)).
Only a rung crossing reaches the backend's arm, resolved once at open by
`resolve_rate_mode` (`encoder.rs:949`).

```mermaid
flowchart TD
    T["AIMD target_bps"] --> C["coarsen_bitrate<br/>nearest ladder rung"]
    C -->|"same rung as the running maxrate"| N["no-op"]
    C -->|"rung crossed"| M{"RateReconfig<br/>resolved at open"}
    M -->|"NVENC: InPlaceVbr"| V["write rc_max_rate + rc_buffer_size<br/>FFmpeg reconfigures on the next send_frame<br/>0.004 ms, no IDR with patch 0001"]
    M -->|"QSV with the flag ON: InPlaceCbr"| Q["write bit_rate + rc_max_rate + rc_buffer_size<br/>MFXVideoENCODE_Reset answers −14 on Iris Xe<br/>the encoder is unusable after it<br/>after a QVBR open the Reset keeps QVBR"]
    M -->|"QSV flag OFF, AMF, VideoToolbox, VAAPI, D3D12, Vulkan: Rebuild"| R["reopen at the new maxrate<br/>a fresh IDR plus the open's cost<br/>QSV under qsv_rate_mode qvbr reopens at QVBR"]
    R -->|"bg_rebuild on a direct path, bg_rebuild_constrained on a relay"| S["off-thread swap, adopted at quiet on a relay<br/>counted as swaps"]
    R -->|"inline"| I["blocks the pump for the open<br/>counted as rebuilds"]
```

Measured with the sweep described below (20 rate changes 6 M → 200 k → 6 M at
1280×800, 30 frames a rung, `set_ms` the apply alone):

| Backend (host) | Arm | Rate-caused IDRs | Apply | Read |
|---|---|---|---|---|
| `hevc_nvenc` (RTX 5090 Laptop) | in place, unpatched FFmpeg | **20/20** | 0.001–0.008 ms | 0.4.50, 2026-09-02 (#1242) |
| `hevc_nvenc` (the same GPU) | in place, patch 0001 | **0/20**, default and constrained HRD windows alike | 0.004 ms | a patched 0.4.51 build, 2026-09-02; re-read on the released **0.4.187**, 2026-10-29 |
| `hevc_qsv` (Iris Xe) | rebuild, flag OFF | 20/20 | 340–390 ms above 1.5 M, **1.3–2.2 s at or below 1 M** | 0.4.51, 2026-09-02 |
| `hevc_qsv` (Iris Xe) | in place, flag ON | — | `MFX_ERR_INCOMPATIBLE_VIDEO_PARAM`, both `low_power` modes, with and without the buffer write | 0.4.51 and 0.4.62 |
| `hevc_amf` (Radeon 610M) | rebuild | **20/20** | **41–55 ms** | **0.4.187, 2026-10-29** — the 0.4.187 harness filed every one as periodic (below); the corrected harness reads `total_rate_idr: 20`, `pass: false` |
| `hevc_d3d12va`, `hevc_vulkan` (the dev box) | rebuild | 20/20 | 42–77 ms | FR-78 P2 |
| `*_vaapi` | rebuild, by construction | — | unmeasured | — |
| `hevc_videotoolbox` (Apple M5 Pro) | rebuild | **20/20** | **8–12 ms** | **0.4.201, 2026-11-05**; patch 0002 would remove the IDR (A3's open decision) |

So the two rebuild families are not one: QSV's rebuild is a multi-second stall at
the rates a slow link runs, while VideoToolbox (8–12 ms), AMF, D3D12 and Vulkan
(40–80 ms) rebuild fast and pay only the IDR. The rationing a backend needs follows from its row, which is why A4
retires heuristics per backend rather than deleting them.

In the field `av1_nvenc` moves the same way. A relayed CORPLAP-2 session on 0.4.201
crossed 13 rungs in place, down to 550 k and back up to 3 M, with `rebuilds=0`, and
none of the moves brought an IDR of its own (FR-62 AC2/AC3, 2026-11-05). Patch 0001
is in `nvenc.c`'s `reconfig_encoder`, which `h264_nvenc`, `hevc_nvenc` and
`av1_nvenc` share.

⚠️ **Above the ladder the controller moves nothing.** The top rung is 25 Mbps. A
direct `av1_nvenc` session at 144 fps on the dev box (0.4.186, 2026-10-29) climbed
`target_bps` 34 → 65 Mbps in eight AIMD steps while `rate_moves` stayed 0: every step
coarsened to the top rung and `set_bitrate` returned. Until its first rung crossing the
encoder runs at the maxrate it opened with, and after that at the rung, never at the target.

**What the heartbeat says** (`FFmpeg DC pump heartbeat`, `peer.rs:10994-11027`):

| Field | Meaning |
|---|---|
| `inplace_rate` | `supports_dynamic_bitrate()`: the backend applies in place (NVENC always, QSV only with the flag) |
| `rate_moves` | in-place writes |
| `rebuilds` | synchronous reopens, the inline arm |
| `swaps` | background-rebuilt encoders adopted. Read it beside the two above: on a direct QSV session every rate move lands here and only here (FR-65) |
| `dims_swaps` | reopens for a resolution change (FR-70 M2) |
| `idr_count` | every keyframe the encoder emitted, including one per frame while the DC is not open yet (`dc_unopen_drops`; a relayed session on 2026-10-31 started at 18), so baseline it at the first heartbeat. To isolate the rate-caused ones, read it per window against `dims_swaps`, the session's `keyframe_requests` (on `rc:session.stats`; `PLI/FIR → forcing keyframe`, `peer.rs:883`, is the RTP path's line) and `frames_dropped_backpressure`, because each shed asks a key frame of its own, at the shed (the chain rule, FR-148 P4b-6 step 6f; FR-62 AC3's read) |
| `chain_withheld` | the frames the chain rule withheld from the owner's send queue since the pump started, cumulative as `frames_dropped_backpressure` is: after a shed, every delta until a key frame ([rate-control.md](rate-control.md#the-chain-rule-fr-148-p4b-6-step-6f--after-a-shed-no-frame-until-a-key-frame)). A shed is counted there, never here |
| `reconfig_forces_idr` | whether the pump rations a move as an IDR: `false` on patched NVENC, `true` for QSV-CBR and every rebuild. `ROOMLERD_ENCODER_NVENC_ASSUME_IDR=1` flips NVENC back |

**The read for any host** — the FR-62 A0 sweep (`app.rs:7275`):

```
roomlerd encoder-smoke --reconfigure-sweep --codec hevc --encoder hardware [--constrained] [--json]
roomlerd encoder-smoke --reconfigure-sweep --name hevc_amf --codec hevc --json   # a backend the cascade outranks
roomlerd encoder-smoke --reconfigure-sweep --name hevc_videotoolbox --codec hevc --json   # a Mac, as root
```

Per rung it prints `set_ms`, `rate_idr`, `periodic_idr`, `mean_bytes`, the
bytes-per-frame `ratio` against `target ÷ fps ÷ 8`, `first3_max` and
`trailing_mean`; `--json` emits one `ROOMLER_A0_JSON:{…}` line. Two rules the first
reads taught it:

- **The rate change is charged with the keyframe on the rung's first output frame**
  (`sweep_attribute_idrs`, `app.rs:7536`), not on frame 0. AMF answers the frame that
  fed the rebuilt encoder one call later, so the frame-0 rule filed its rebuild IDR as
  "periodic" on all 20 rungs of the Radeon 610M read and reported `total_rate_idr: 0`
  for a backend that rebuilds on every move.
- **The verdict's basis is per backend** (`sweep_verdict`, `app.rs:7565`). Every
  backend must show no rate-caused IDR and an apply under 5 ms. Only QSV, which runs
  CBR (`select_rc_mode` takes the CBR branch because the session opens with
  `rc_max_rate == bit_rate`), is also gated on the ratio (±25 %) and the burst
  (≤ 2×): a quality-driven backend sits under its cap on compressible content, so the
  RTX read printed `pass: false` on a 0.985 ratio deviation with 0/20 IDRs and a
  0.004 ms apply. The JSON names the basis (`"basis":"idr+apply"` or
  `"idr+apply+tracking"`). ⚠️ With `qsv_rate_mode = qvbr` QSV is quality-driven too,
  and the sweep still gates it on the ratio, so its `pass` says nothing then: read
  `rate_idr` and `set_ms` ([QSV off constant bitrate](#qsv-off-constant-bitrate-fr-148-p2)).

**The patch and its gate.** `.github/ffmpeg-patches/0001-nvenc-no-idr-on-bitrate-reconfig.patch`
drops `resetEncoder = forceIDR = 1` from `nvenc.c`'s bitrate-only reconfigure.
`vendor-ffmpeg-windows.yml` applies it to the Windows and both Linux assets and
writes `ROOMLER-PATCHES.txt` (sha256 per patch) into each; `release-agent.yml`
refuses to tag when an asset's manifest differs from the committed patches
(`.github/workflows/release-agent.yml:449-471`, `:1172` for arm64). The pump reads
one const, `NVENC_RECONFIG_FORCES_IDR` (`encoder.rs:973`), so the binary and the
FFmpeg it links cannot disagree. The macOS builder carries no patch today.

**Switches, and when each retires:**

| Switch | Default | What it does | Retires when |
|---|---|---|---|
| `encoder_inplace_rate` / `ROOMLERD_ENCODER_INPLACE_RATE` (`encode/mod.rs:392`) | off | ON: QSV applies in place (measured broken on Iris Xe) and NVENC sizes its buffer to the open's window (`inplace_rate_bufsize`, `:405`). OFF is the pre-A1 behaviour, pinned by `encode::tests::inplace_rate_off_writes_the_pre_a1_one_times_window` and `encoder::tests::rate_mode_resolves_per_backend_and_flag` | QSV has an in-place path (patch 0004) or the arm is dropped |
| `ROOMLERD_ENCODER_NVENC_ASSUME_IDR` (`:371`) | off | reverts NVENC to the IDR-rationing pump path | a release of constrained NVENC heartbeats with `idr_count` flat across `rate_moves` |
| `bg_rebuild_constrained` (`:515`) | on | a constrained session's rebuild runs off-thread (#1254), adopted at quiet | never while a rebuild backend exists |
| `qsv_rate_mode` / `ROOMLERD_QSV_RATE_MODE` (`encode/ffmpeg/encoder.rs:3783`) | `cbr` | `qvbr`: an HEVC or H.264 QSV open leaves constant bitrate for QVBR, its target at 0.9 × the cap, and every rebuild follows ([below](#qsv-off-constant-bitrate-fr-148-p2)). `cbr` is today's open, byte for byte | FR-148 P5 deletes the constant-bitrate path, and the switch with it |

**Open**: QSV's `mfxExtEncoderResetOption` (patch 0004, an FFmpeg-level change),
VideoToolbox's A0 on a Mac, and A4's per-backend retirements — NVENC can shed its
rationing, QSV keeps `coarsen_bitrate`, and AMF, D3D12 and Vulkan keep it for the IDR.

Every rate-control switch, with the evidence that retires it and the phase that
deletes it, is in the registry:
[`rate-control.md` § Kill switches](rate-control.md#kill-switches-and-when-each-retires--the-registry-fr-62-ac4).

### QSV off constant bitrate (FR-148 P2)

Every QSV open hands FFmpeg `bit_rate` = `maxrate` = the cap (`build_encoder`,
`encoder.rs:2048-2053`), and FFmpeg 9.0.1's `select_rc_mode` reads that equality as
constant bitrate (`libavcodec/qsvenc.c:628-631`). The runtime then pads every frame to
`maxrate ÷ fps ÷ 8` bytes, a keepalive of a still screen as much as a frame of motion,
and `global_quality` is never read. [FR-148](fr/FR-148-path-measured-plan-follows.md)
measured what follows on CORPLAP-1: a still screen spends the cap (about 0.9 Mbit/s of
keepalive filler in a 1.64 Mbit/s session), and every real frame, a caret blink's too,
is over the pump's 4 KB motion threshold (`DEFER_MOTION_MIN_BYTES`, `peer.rs:10459`), so
a rebuild-bound rate apply that waits for quiet waits for good: 0 rate moves in 16,719 s.

`qsv_rate_mode = qvbr` (`ROOMLERD_QSV_RATE_MODE`) opens HEVC and H.264 QSV off that
equality. `QsvRateOpen` (`encoder.rs:3756`) decides it once per open inside
`build_encoder`, so every open that function makes is decided the same way: a session's
first open (`new_with_dispatch_opts`, `encoder.rs:1827`), the probe's, the
make-before-break rebuild (`open_rebuilt`, `:2799`), the rate, resolution and GPU-device
reopens (`reopen`, `:2843`), the `vp9_qsv` probe (`:1576`) and a recording's.

```mermaid
flowchart TD
    O["a QSV open in build_encoder<br/>QsvRateOpen::plan reads qsv_rate_mode"] -->|"cbr, unset or anything else"| T["today's open, no line of its own<br/>bit_rate = maxrate = the cap<br/>select_rc_mode: CBR"]
    O -->|"qvbr, but vp9_qsv, av1_qsv or a recording"| K["today's open<br/>one info line says why"]
    O -->|"qvbr, hevc_qsv or h264_qsv, live"| Q["tier 1 once, at bit_rate = 0.9 × the cap<br/>maxrate = the cap, global_quality kept<br/>select_rc_mode: QVBR"]
    Q -->|"opens"| A["info: opened at QVBR"]
    Q -->|"refused, or no context"| F["warn with the error<br/>today's tier 1, then today's ladder<br/>not asked again in this process"]
```

What FFmpeg makes of the two opens, read from its source (n9.0.1, the pin on every
platform). None of it is measured yet:

| | Today (`cbr`) | `qvbr` |
|---|---|---|
| The context | `bit_rate` = `rc_max_rate` = the cap, `global_quality` = the CQ | `bit_rate` = 0.9 × the cap, `rc_max_rate` = the cap, `global_quality` = the CQ |
| `select_rc_mode` | CBR, the first branch with a bit rate (`qsvenc.c:628-631`) | QVBR (`:641-643`): ICQ and AVBR both need no `rc_max_rate` (`:623-626`, `:633-639`) |
| `init_video_param` | `TargetKbps`, `MaxKbps`, `BufferSizeInKB`, `InitialDelayInKB`, `BRCParamMultiplier` | the same fields, plus `QVBRQuality` = the CQ clipped to 0–51 (`:913-921`) |
| Look-ahead, `mbbrc`, `extbrc`, `low_delay_brc` | unset | unset |
| An in-place rate move (`encoder_inplace_rate`) | `update_bitrate` resets the BRC with the new fields (`:2410-2441`) | the same, and the method is not chosen again: the session stays QVBR, with the target written at the cap |

Which opens move:

| Open | With `qvbr` | Why |
|---|---|---|
| `hevc_qsv`, `h264_qsv`: 4:2:0 or 4:4:4, CPU or GPU input, either `low_power` | QVBR first | the case P2 is for |
| `vp9_qsv` | today's | FFmpeg 9.0.1 attaches no coding-option buffer to VP9 (`qsvenc.c:964-965`), so `QVBRQuality` would never reach the runtime |
| `av1_qsv` | today's | Intel's AV1 encoder fails a keyframe over its budget mid-session and hangs the driver (rc.443). A refusal there would come after the open, where no fallback reaches, and no QSV AV1 host has measured it |
| A recording (`gop_override`) | today's | FR-85's rate control stays |
| Tiers 0, 2 and 3 | today's | the QVBR attempt is tier 1's alone, so a refusal costs one open and never a lower tier |

**The fallback.** One open at QVBR, with tier 1's whole option dict, at the colour the
ladder is on. If FFmpeg refuses it (`ENOSYS` when the runtime's `MFXVideoENCODE_Query`
refuses a parameter, `qsvenc.c:1287-1292`) or the context fails before it, tier 1 runs
exactly as today, with today's ladder and colour fallback after it, and one warning
carries the error. The refusal is remembered for the process (`QvbrKey`: the encoder,
its chroma, its `low_power`), so a host that refuses pays one extra open, once. The
memory does not know the cause: a QVBR open that fails over another of tier 1's
options, or over the colour description, ends QVBR for that key in this process too.
The next line tells them apart. The two opens differ only in `bit_rate`, so if tier
1's `ffmpeg encoder opened with quality + low-latency options` follows the warning,
QVBR alone was refused; `ffmpeg open rejected the low-latency knobs` means tier 1
fails on this host anyway. Only tier 1 asks: with both QSV low-latency knobs emptied
(`ROOMLERD_FFMPEG_QSV_ASYNC_DEPTH` and `ROOMLERD_FFMPEG_QSV_FORCED_IDR` set empty, the
escape hatch for a driver that refuses them) there is no tier 1, so no open asks and
no `FR-148` line is written.
A warning from the runtime is no refusal: FFmpeg opens on it (`:675-698`, `:1820-1826`),
so a runtime that quietly runs another mode shows only in the bytes. The probe child
reads the same switch (a config fallback reaches it as an environment variable) and
opens the same way, so the probe and a session agree about the cell. The caps cache
hashes the knob, so a change re-probes. ⚠️ A QVBR open that kills the probe child costs
the cell, as any death in an open does, until the switch is off again.

**The log.** With the switch off, nothing new. With it on, one line per QSV open,
beside tier 1's own (none without a tier 1, above):

| Line | Level | When |
|---|---|---|
| `FR-148: the QSV encoder opened at QVBR, its target under its cap` (`bit_rate_bps`, `maxrate_bps`) | info | QVBR opened |
| `FR-148: the QSV encoder did not open at QVBR, so it opens as today, at constant bitrate` (`error`) | warn | the first refusal in the process |
| `FR-148: this QSV encoder refused QVBR earlier in this process, so it opens at constant bitrate` | info | every later open of that encoder, chroma and `low_power` |
| `FR-148: the QSV rate switch asks for QVBR, and this open stays at constant bitrate` (`why`) | info | `vp9_qsv`, `av1_qsv`, a recording |

**Turning it on for one device.** The person at the device runs `roomler config set
qsv_rate_mode qvbr`, then `roomler restart`; on a Windows machine-wide install the
signed-in user may, with no elevation ([installation.md](installation.md)). The
daemon's start line `config-backed env fallbacks registered` then lists
`QSV_RATE_MODE`. `roomler config set qsv_rate_mode cbr` and a restart undo it.
Remote config cannot set it.

**The read** (FR-148 AC13). On a still screen, two FFmpeg DC heartbeats apart:
Δ`bytes_written` ÷ Δ`frames_sent` is the bytes a frame, and `keepalive_bytes` ÷
`frames_keepalive` the same for one window's keepalives. At constant bitrate both are
`maxrate_bps` ÷ `target_fps` ÷ 8, about 10.6 KB at 2.55 Mbit/s and 30 fps (FR-148
measured 10,638 bytes). At QVBR they should fall well under it. The still screen's rate
in kbit/s is Δ`bytes_written` × 8 ÷ `window_ms`; AC13 asks under 300. Whether Iris Xe's
runtime takes QVBR on `low_power=1`, and what a still frame then costs, is owed that
read on silicon.

### After a hold: what each FFmpeg encoder spends (FR-148 O18)

Under `inflight_budget = on` the in-flight budget holds frames on a relayed session
([FR-148](fr/FR-148-path-measured-plan-follows.md) D51, B4). Both data-channel pumps run
that gate before they capture: the FFmpeg pump re-polls it every 2 ms
(`agents/roomlerd/src/peer.rs:8761-8851`) and captures after it (`:8900`), and its
encoder stamps each frame with the capture's time (`encoder.rs:97-100`, `:2519-2524`), so
a hold of H ms reaches the encoder as a pts gap of one interval plus H. libvpx, the
VP9-444 pump's encoder, grants that gap: after a 500 ms hold its next three seconds
carried 826, 500 and 411 kB against 389 kB for a second on time. That is why that pump
charges libvpx each frame's gap less the time its gate held it, never less than the
interval (`agents/roomlerd/src/encode/charge.rs:82`,
[rate-control.md](rate-control.md#b4g-a-frame-is-charged-its-gap-less-the-time-the-gate-held-it-d51)).
The FFmpeg encoders budget by no pts, so O18 asked what they do with the same gap. (Since
#5484 an NVENC frame is told its share of the target, by a gap that a hold is taken out of:
[rate-control.md](rate-control.md#a-frames-share-of-the-target-5484-fr-148--the-encoder-spends-what-it-is-allowed-at-the-frame-rate-the-session-has).)

**Every NVENC and AMF encoder holds, to the byte.** `o18_spend_after_a_hold`
(`encoder.rs:5353-5765`) opens each encoder as a relayed session does (`new_preferred`
with `constrained`, as `FfmpegDcCodec::open` does at
`agents/roomlerd/src/peer.rs:5733-5736`; `hevc_nvenc`
4:4:4 through `new_hevc_adaptive`) and feeds it two arms, a fresh encoder each: three
seconds at the frame interval, a 500 ms jump in the pts, three more seconds (`hold`);
and the same frames with no jump (`interval`). The content is the libvpx cell's, a grey
frame with a window of fresh noise on every frame, so the cap binds. On the dev box (RTX
5090 Laptop + Radeon 610M, the vendored FFmpeg 9.0.1) every frame of the `hold` arm came
out the size it is in the `interval` arm, on every encoder in every row: the gap moves
no byte, so whatever these encoders budget by, it is not the pts. Each row ran twice,
with the same bytes. The FFmpeg 9.0.1 command line, with the options the pump opens with
and no roomler code, reads the same, and both vendors hand the gap back in their
packets' pts (ffprobe reads 2.966667 s, then 3.500000 s), so it reached them. As a
control, libvpx-vp9 at one-pass CBR on the same command line moves every frame after the
gap and spends 1.95 times the on-time second in the first second after it.

| Encoder | Row | On time (B) | The three seconds after (B) | `x_on_time` | Verdict | Command line, R1: on time → first second after |
|---|---|---|---|---|---|---|
| `h264_nvenc` | R1 | 418,021 | 417,646 · 418,270 · 418,125 | 1.00 | holds | 431,016 → 430,917, 1.00, holds |
| `hevc_nvenc` | R1 | 412,461 | 390,402 · 390,657 · 390,650 | 0.95 | holds | 388,615 → 388,335, 1.00, holds |
| `hevc_nvenc` 4:4:4 | R1 | 389,360 | 391,447 · 391,774 · 391,883 | 1.01 | holds | 406,452 → 406,644, 1.00, holds |
| `av1_nvenc` | R1 | 434,611 | 409,449 · 400,553 · 399,497 | 0.94 | holds | 443,490 → 416,886, 0.94, holds |
| `h264_amf` | R1 | 430,823 | 430,525 · 431,071 · 430,820 | 1.00 | holds | 439,653 → 439,547, 1.00, holds |
| `hevc_amf` | R1 | 398,764 | 398,559 · 399,214 · 398,555 | 1.00 | holds | 417,465 → 416,510, 1.00, holds |
| `av1_amf` | R1 | | | | not opened: AMF has no AV1 encoder on the 610M (`Encoder not found` at the open) | |
| `h264_nvenc` | R2 | 267,792 | 274,652 · 270,910 · 277,934 | 1.03 | holds | |
| `hevc_nvenc` | R2 | 275,044 | 274,207 · 275,857 · 267,706 | 1.00 | holds | |
| `hevc_nvenc` 4:4:4 | R2 | 283,741 | 270,763 · 283,997 · 272,409 | 0.95 | holds | |
| `av1_nvenc` | R2 | 270,979 | 261,999 · 262,196 · 261,690 | 0.97 | holds | |
| `h264_amf` | R2 | 240,393 | 240,186 · 240,202 · 240,383 | 1.00 | holds | |
| `hevc_amf` | R2 | 265,302 | 269,356 · 268,812 · 268,088 | 1.02 | holds | |
| `hevc_nvenc` | R3 | 278,274 | 276,607 · 232,755 · 273,138 | 0.99 | holds | |
| `hevc_amf` | R3 | 223,827 | 215,075 · 215,890 · 216,758 | 0.96 | holds | |
| libvpx-vp9, the control | R1 | | | | | 370,816 → 721,384, 1.95, grants |

R1 is 640×360 at 30 fps and 3 Mbit/s (a cap of 375,000 B a second) with a 200×120 noise
window; R2 is 1280×720 at 30 fps and 2 Mbit/s (250,000 B) with a 400×240 window; R3 is R2
at 60 fps. The hold is 500 ms in every row. `x_on_time` is the first second after the hold
over the on-time second, and the verdicts take the libvpx cell's thresholds: `grants` at
1.25 or more, `holds` at 1.10 or less. An `x` under 1 is the encoder settling, not the
hold: the `interval` arm reads the same figure. The command line's noise is lavfi's, not
the cell's, so its bytes differ from the cell's; its verdict and its two arms compare.

What each encoder opened with, read back from its context and private options after the
open:

| | NVENC | AMF |
|---|---|---|
| Options (`encoder_options`, `encoder.rs:314-383`, `:439-453`) | `rc=vbr`, `cq=22` (H.264: 20), `preset=p4`, `tune=ll`, `rc-lookahead=0`, `bf=0`, `forced-idr=1`, `maxrate` the cap, `bufsize` 2×, `delay=0`; `profile=rext` for 4:4:4 | `rc=vbr_latency`, `qp_i` = `qp_p` = 22 (H.264: 20), `maxrate` the cap, `bufsize` 2×, `query_timeout=1` |
| The context | `bit_rate` 0, `rc_max_rate` the cap, `rc_buffer_size` **0**, `framerate` fps/1, `time_base` 1/1000000, `gop` 64800, no B-frames | `bit_rate` = `rc_max_rate` = the cap, `rc_buffer_size` 2× the cap, initial occupancy ¾ of it; the same frame rate, time base and GOP |
| HRD buffer | none from FFmpeg: its `cq` block zeroes `bit_rate` and the VBV after `bufsize` is mapped ([FR-31](fr/FR-31-opening-keyframe-budget.md), read in n8.1). 9.0.1 does the same: the command line writes `CPB properties: bitrate max/min/avg: 3000000/0/0 buffer size: 0` | 2× the cap |
| Latency | a packet on every call from the first | the first packet one call late, then one a call |

⚠️ `query_timeout` is not an option of FFmpeg 9.0.1's AMF encoders: `ffmpeg -h
encoder=hevc_amf` lists none, and the cell reads it back as absent. The open goes through
without it, and AMF runs at its default `async_depth` of 16; the latency above is what
that gives.

**What it leaves open.** `av1_amf` (no AV1 encoder on the 610M), QSV at QVBR, VAAPI,
VideoToolbox, D3D12 and Vulkan are not measured here, and the cell refuses those families
by name; QSV at constant bitrate sizes every frame by its configured rate (above). It is
one host with one driver a vendor, fed CPU frames (`--features ffmpeg-encoder` alone). A
`full-hw` session can hand the same encoder GPU-resident frames
([FR-118](#gpu-resident-frames-the-input-path-fr-118)) with the same rate-control
options, and that path is not measured here. Rows not measured here stay under O18's
ruling.

### What an NVENC does with a rate of its own for each frame (#5484)

Read on an RTX 5090 Laptop, the vendored FFmpeg 9.0.1, at 1920x1200, 60 frames a second and a
rung of 3 Mbit/s, with a pane of text that scrolls
(`agents/roomlerd/src/encode/ffmpeg/encoder.rs:5768`):

| | What it does |
|---|---|
| `rc_max_rate` written before a frame | acts on that frame, up and down: ×3 and ×1 in turn give every second frame three shares. A key frame right after the return was 40 KB on HEVC against 34, and the same on AV1; still at ×3 it was 99, which is why a key frame is never given more |
| the cost of a write | none that `submit_us` shows, at every frame |
| `rc_buffer_size` under about a third of a second of the rate given | `cq` stops binding: the encoder spends all it is given, down to quantizer 0. So with more than the rung it goes only to a frame that was short of bits. A frame after a sharp one has it with the rung at most, where it bounds the first large change |
| `rc_buffer_size` of about two frames at the rate given, on a frame that is short | HEVC and H.264 leave their coarsest quantizer, under the rung too: at half the rung with 8 ms a movement on H.264 starts with 17 KB, at three rungs with 100 ms with 56. AV1 does not follow it: it gains from the rate, and from 50 ms up. H.264 follows nothing else: with the higher rate alone it stays at 49. That is how this driver takes a reservoir that changes; another one may differ |
| `rc_buffer_size` of a second, with ×3 | a page turned in the middle of a scroll takes the reservoir: 69 KB on AV1 and 61 on HEVC, against 37 and 39 without the lift |
| a hard picture | overshoots its share, today as well: AV1 has no quantizer above 255 to go to |

⚠️ A rate the driver refuses is not seen. FFmpeg writes the new values into its own
configuration before the call (`nvenc.c`, 9.0.1), so on a failure it logs, takes the frame, and
does not try that value again. `given_bps` in the heartbeat is what was asked. No such failure
was seen here.

AMF opens again for a rate (41 to 55 ms and a key frame), so none of this is read on it.

**Running it.** From an x64 Native Tools prompt (`vcvars64`), with the vendored FFmpeg
staged under `C:\ffmpeg-pin`
([FR-77 P0](#building-the-ffmpeg-backend-locally-on-windows-fr-77-p0)) and
`LIBCLANG_PATH` set to your LLVM's `bin`:

```bat
@echo off
set "PKG_CONFIG_PATH=C:\ffmpeg-pin\installed\x64-windows-static-md\lib\pkgconfig;C:\ffmpeg-pin\libvpx\lib\pkgconfig"
set "PKG_CONFIG_ALLOW_SYSTEM_LIBS=1"
set "PATH=C:\ffmpeg-pin\bin;%PATH%"
set "CMAKE_POLICY_VERSION_MINIMUM=3.5"
set "CARGO_BUILD_JOBS=2"
rem o18_ runs R1, R2 and R3 in turn; o18_r2 runs one row.
cargo test -p roomlerd --lib --features ffmpeg-encoder -- --ignored o18_ --nocapture --test-threads=1 --skip clipboard::
```

Each row is its own test (`o18_r1_640x360_at_30_fps_and_3_mbit`,
`o18_r2_1280x720_at_30_fps_and_2_mbit`, `o18_r3_1280x720_at_60_fps_hevc`), and the cell
reads no environment. Every row holds 500 ms, with a 200×120 noise window at 640×360
scaled with the frame; R1 and R2 take every NVENC and AMF name and `hevc_nvenc` in 4:4:4
too, R3 only `hevc_nvenc` and `hevc_amf`. Each encoder prints an `O18 open` line (the
options, the context, the private options), an `O18 name=` line per arm, and a `summary`
line whose `same_frames` counts the frames the two arms agree on. The command-line check,
for `hevc_nvenc` (`hevc_amf`: `-rc vbr_latency -qp_i 22 -qp_p 22 -maxrate 3000000
-bufsize 6000000 -b:v 3000000 -bf 0`; the `interval` arm drops `+gte(N,90)*0.5/TB`):

```sh
ffmpeg -f lavfi -i "color=c=0x282828:s=640x360:r=30[bg];color=c=0x808080:s=200x120:r=30,noise=alls=100:allf=t+u[n];[bg][n]overlay=220:120:shortest=1,format=nv12,setpts='N/30/TB+gte(N,90)*0.5/TB'[out0]" \
  -frames:v 180 -c:v hevc_nvenc -rc vbr -cq 22 -preset p4 -tune ll -rc-lookahead 0 -bf 0 -forced-idr 1 \
  -maxrate 3000000 -bufsize 6000000 -delay 0 -b:v 0 -g 64800 -fps_mode passthrough -enc_time_base 1:1000000 hold.nut
ffprobe -v error -select_streams v:0 -show_entries packet=pts_time,size -of csv=p=0 hold.nut
```

`-r` is left out: FFmpeg 9.0.1 refuses it beside `-fps_mode passthrough`, and the encoder
takes the graph's 30 fps.

## Software encoders: the clock and 60 fps (FR-112)

A host with no hardware encoder (an Asahi Mac, a Linux box without VAAPI) encodes in software: libvpx for VP9
4:4:4 on the DataChannel, OpenH264 on the RTP track. Until FR-112 both were pinned at 30 fps, and on Apple
Silicon even 30 was out of reach. The constant was not the limit. **The scheduler was**: Linux's energy-aware
scheduling gives a thread that works a third of every frame period a low clock on an efficiency core, until its
work fills the period.

| Live, the Asahi M2 Pro (2048×1080) | 0.4.141 | with the clock (P1) | + the tier (P2) |
|---|---|---|---|
| OpenH264 encode, 30 fps target | 16.1 ms | **5.2 ms** | — |
| VP9-444 over the DataChannel | 27 fps, 3.5 cores | — | **56.3 fps**, 1.6 cores |
| H.264 over RTP | 28.7 fps | — | **56.2 fps** |
| a still screen, VP9-444 | 44 % of a core | 13 % | 13 % |

The same OpenH264 frame costs 6 ms back to back and 16–20 ms at a 30 fps cadence, even pinned to the
performance cores: per-frame time tracks the idle gap. A clocked-down core is slow, not idle, so the clock also
**lowers** the CPU time a session costs.

```mermaid
flowchart LR
    S["session opens<br/>(software encoder, Linux)"] --> T["target 60"]
    T --> E["encode timed per frame<br/>(heartbeat window)"]
    E --> P{"SoftwarePace:<br/>sustains ≥ 55?"}
    P -->|yes| R60["run at 60"]
    P -->|no| RP["paced to what it sustains<br/>(5-fps steps, never below 30)"]
    R60 & RP --> B["bitrate base ×√(fps/30)<br/>OpenH264: frame rate + 2 s keyframe period"]
    B --> E
    C["encode/clock.rs:<br/>uclamp_min 1024 on the encoding<br/>and capture threads"] -. the clock .-> E
```

- **The encoder asks for its clock** (P1, `encode/clock.rs:96`). On Linux the encoder thread, OpenH264's worker
  and the DRM capture worker each set their own utilisation clamp (`sched_setattr`, `SCHED_FLAG_UTIL_CLAMP_MIN`,
  `uclamp_min` 1024, `encode/clock.rs:50`), keeping their policy and priority. A clamp counts only while the
  thread is runnable, and threads it starts afterwards inherit it: libvpx's workers, and Mesa's shader-cache
  thread from the capture worker's EGL. Kill switch: `ROOMLERD_ENCODER_CLOCK=0`.
  - ⚠️ **Not the async runtime.** Clamping every daemon thread was measured and added nothing (56.3 fps either
    way), and a clamped runtime would clock up every timer the daemon wakes for, with no session open.
  - macOS and Windows have requests of their own, and each OS's default follows its own hardware's numbers
    ([below](#the-clock-on-macos-and-windows-fr-112-p3)).
- **Software paths target 60, paced to what they sustain** (P2). `SoftwarePace` (`encode/encode_pressure.rs:242`)
  runs FR-1's `FpsPace` over its own encode EWMA. It is its own EWMA so that `ROOMLERD_ENCODE_PRESSURE=0`, the
  hardware path's switch, cannot turn the software pace off as a side effect. The pace is never below 30
  (`SW_PACE_FLOOR_FPS`, `encode/mod.rs:932`), so a host that cannot sustain 30 runs exactly as it did before.
  The RTP pump starts at 60 under the tier (`target_fps_with_tier`, `peer.rs:123`). The auto-fps-cap that drops
  a software encoder to 30 applies only where the tier is off: Windows and macOS by default, where the WGC
  readback it was written for lives.
  - ⚠️ **On by default on Linux only** (`sw_fps_60_enabled`, `encode/mod.rs:916`). On a host whose clock was
    never the limit, 60 frames cost twice the CPU of 30, and an attended desktop pays for it. So on P3's numbers
    the operator kept the tier off on Windows and macOS until a live read
    ([below](#what-the-numbers-recommend)): `ROOMLERD_SW_FPS_60=1` opts in, `=0` gives back 30 everywhere.
  - ⚠️ **A step up waits for headroom** (P2d, `SW_PACE_UP_MARGIN_FPS`, `encode/encode_pressure.rs:255`).
    `FpsPace` was meant to hold an engaged pace until the estimate moved a full step, but it compared two 5-fps
    steps, which always differ by at least a whole step, so on 0.4.142 a pace on a step boundary moved every
    window the estimate crossed it. The software pace steps down at once and up only when the encoder clears the higher step by
    2.5 fps; `ROOMLERD_SW_PACE_UP_MARGIN=0` gives back 0.4.142's pace. A unit test replays the field trace that
    found it, window for window. The hardware pace keeps margin 0 until it is measured on hardware
    ([#2432](https://github.com/gjovanov/roomler-ai/issues/2432)).
- **The bitrate base follows the rate the pump runs at**, by √(fps/30) (`bitrate_base_for_fps`,
  `encode/mod.rs:901`): exactly the old figure at 30, ×1.41 at 60. A linear ×2 bought nothing when it was
  measured.

### The clock on macOS and Windows (FR-112 P3)

Linux's clamp has no counterpart elsewhere, so each OS has a request of its own. Both are measured, and each default
follows its numbers (`DEFAULT_ON`, `encode/clock.rs:56`), the operator's decision on them
([#2430](https://github.com/gjovanov/roomler-ai/issues/2430)): on Windows a software encoder's thread asks, and on
macOS nothing does. **On a hybrid Windows laptop the request doubles H.264's speed, for 9–35 % more energy a frame. On a
desktop it helps a little. On a Mac it changes nothing.** A hardware encoder's thread stays out on both
(`HARDWARE_DEFAULT_ON`, `encode/clock.rs:63`): [its numbers](#windows-a-hardware-encoders-thread-stays-out) don't earn
it. `ROOMLERD_ENCODER_CLOCK=0` never asks, and `=1` asks on every thread that can.

```mermaid
flowchart LR
    T["a thread that encodes<br/>or captures starts"] --> S{"ROOMLERD_ENCODER_CLOCK"}
    S -->|"0"| N["asks for nothing"]
    S -->|"1"| A["asks the OS"]
    S -->|"unset"| D{"did this OS gain?"}
    D -->|"Linux"| A
    D -->|"macOS"| N
    D -->|"Windows"| E{"what encodes<br/>on this thread?"}
    E -->|"a software encoder"| A
    E -->|"a hardware encoder"| N
    A --> L["Linux: uclamp_min 1024"]
    A --> M["macOS: QOS_CLASS_USER_INTERACTIVE"]
    A --> W["Windows: out of power throttling"]
```

| | Linux | macOS | Windows |
|---|---|---|---|
| The request | `uclamp_min` 1024 | the QoS class `QOS_CLASS_USER_INTERACTIVE`, `pthread_set_qos_class_self_np` (`encode/clock.rs:254`) | Microsoft's "HighQoS": `SetThreadInformation(ThreadPowerThrottling)`, `ControlMask` execution speed, `StateMask` 0 (`encode/clock.rs:312`) |
| Who asks | the encoder thread, OpenH264's worker, the DRM capture worker | the encoder thread, OpenH264's worker, the capture worker (`capture/scrap_backend.rs:171`) | a software encoder's thread (libvpx's encoder thread, OpenH264's worker); **not** a hardware encoder's thread, unless `=1`; **never** Media Foundation's worker (`encode/mf/mod.rs:199`) |
| Threads it starts | inherit it | **do not** | **do not** |
| `ROOMLERD_ENCODER_CLOCK` unset | asks | does not ask | a software encoder's thread asks, a hardware encoder's does not |
| The bench's `clock=` | `clamped` | `qos-user-interactive` | `unthrottled` |
| A refusal | no `CONFIG_UCLAMP_TASK`, or a cgroup limit | `EPERM`, only for a thread that left the QoS system through `pthread_setschedparam`, which the daemon never calls | logged with its `GetLastError` |

- ⚠️ **Not inherited, so libvpx's workers are outside the request.** `pthread_create` starts a thread at
  `QOS_CLASS_DEFAULT` whatever its creator runs at (`sys/qos.h`). On Windows a thread started after the request
  reads `ControlMask` 0, with the system in charge again; Microsoft documents neither that read nor the
  inheritance, so the unit tests in `encode/clock.rs` record what each OS does, on a real Mac and a real Windows.
  OpenH264 encodes one slice on its one worker, so an H.264 frame is wholly covered. VP9-444 does measure short: on
  the laptop below its p50 falls 23–35 % where H.264's falls 53–60 %, so its workers are the next lever if that
  matters.
- ⚠️ **On Windows, record the power source.** Microsoft's [Quality of Service](https://learn.microsoft.com/en-us/windows/win32/procthread/quality-of-service)
  table gives background services the Utility level and hidden windows the Low level, and describes both as
  slowed "on battery". It does not say what they do on AC, and on a hybrid laptop on AC a process with no window
  slows too (below). Only EcoQoS is "always". A read on AC says nothing about the same laptop on battery.
- **macOS's job type is a separate lever.** The daemon's launchd job has run `ProcessType = Interactive` since
  FR-119 P2b-9, which took every thread out of the utility band. The QoS class asks for more than that, for the
  threads on a frame's path. Apple's headers warn that `QOS_CLASS_USER_INTERACTIVE` "is not an energy-efficient
  QOS class to use for large tasks", which is one more reason it is measured first.
- ⚠️ **On macOS `clock=qos-user-interactive` names what was asked for, not what was granted.** Read from outside with
  `ps -M`, the asking threads go from priority 31 to 37 and libvpx's workers stay at 31. It isn't 46 or 47 because XNU
  [squashes user-interactive to user-initiated for a daemon](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/task_policy.c#L887).
- **Measure first**, as FR-112 §2 did: the same frame back to back and at a 30 fps cadence, on the host itself.

  ```bash
  roomlerd encoder-smoke --encoder software --bench --bench-cells rtp:h264 --bench-sizes 1920x1080 --bench-frames 150
  roomlerd encoder-smoke --encoder software --bench --bench-cells rtp:h264 --bench-sizes 1920x1080 --bench-frames 150 --bench-paced
  ```

  A paced row well above its back-to-back twin is the Mac's and Linux's trap. ⚠️ A flat row speaks for its own size
  only, so read a size that leaves the thread mostly idle: on the same Mac a 1920×1080 frame doubles at a 30 fps cadence
  and a 3024×1964 frame does not move. ⚠️ Compare rows at one `--bench-fps` only: at 60 a frame carries half the motion,
  so it costs less whatever the clock does. ⚠️ **One row per process, and on Windows past 10 s** (`--bench-frames 300`
  at 30 fps, 600 at 60). A hybrid laptop's process runs at full speed for 3–4 seconds and at half speed after, so a
  short arm misses it, and a row that starts late in its process reads twice as slow for that reason alone.

  `ROOMLERD_ENCODER_CLOCK=0` or `=1` in front of the same two lines picks the arm, whatever the OS's default (on
  Windows, `$env:ROOMLERD_ENCODER_CLOCK='0'` first). Each is a one-shot process, so no daemon restarts, and a release
  carries both arms, so no test binary has to reach the host. Through `roomler exec` on a Mac, call
  `/usr/local/bin/roomlerd`: exec's `PATH` does not hold it.

  Two reads that need no build. On a Mac, `/usr/bin/time -l` in front of the command reports cycles, and cycles ÷
  (user + sys) is the process's average clock. On Windows, `\Energy Meter(RAPL_Package0_PKG)\Energy` is the CPU
  package's running total, and its raw value counts in picowatt-hours (the same counter's `Power` agrees, on both hosts
  below); read it around an arm and around an idle arm of the same length.

#### Windows: a process halves after a few seconds

On a hybrid laptop (Core Ultra 7 355, AC, Balanced) the first seconds of a process are not what a session lives with.
Without the request, H.264 takes twice as long from about 3–4 s into the process, at any cadence. It happens back to
back and pinned to the fast cores, so neither the idle gap nor core placement is the cause. A desktop (i5-12400) does
not do it.

```mermaid
flowchart LR
    S["a process with no window starts"] --> F["first 3–4 s:<br/>full speed"]
    F --> R{"ROOMLERD_ENCODER_CLOCK"}
    R -->|"=1, the default"| H["full speed stays<br/>1080p H.264: 6.5 ms"]
    R -->|"=0"| L["half speed, at any cadence<br/>1080p H.264: 14.2 ms"]
```

| Laptop, H.264 1920×1080 | `=0`, ms p50 · p95 | `=1`, ms p50 · p95 |
|---|---|---|
| 30 fps cadence, 150 frames (5 s) | 7.42 · 18.64 | 6.58 · 9.78 |
| 30 fps cadence, 300 frames (10 s) | **14.16 · 19.76** | 6.52 · 8.62 |
| back to back, 150 frames (2.6 s) | 6.58 · 9.40 | 6.52 · 9.73 |
| back to back, 1500 frames | **14.44 · 19.94** | 6.53 · 8.64 |
| 30 fps cadence, 300 frames, pinned to the fast cores | **14.24 · 19.48** | 6.53 · 8.80 |

What it costs, in 10 s arms at 1920×1080. Frames a second is the whole bench process, its own scene rendering
included, so it isn't a session's frame rate. It is frames ÷ (the seconds between the arm's two energy reads, less
1.05): the reads add a fixed second of their own, and a 10 s idle arm spans 11.02–11.04 s.

| Host, row, cadence | ms p50 · p95, `=0` → `=1` | frames a second | package W above idle | mJ a frame |
|---|---|---|---|---|
| Laptop, H.264, 30 | 14.15 · 19.82 → **6.65 · 9.27** | **25.6 → 29.8** | 2.90 → 4.53 | 124 → 168 |
| Laptop, H.264, 60 | 13.30 · 15.34 → **6.06 · 7.26** | **30.6 → 59.9** | 3.45 → 7.70 | 119 → 142 |
| Laptop, VP9-444, 30 | 9.36 · 13.27 → 7.05 · 10.50 | 29.7 → 29.8 | 6.38 → 7.33 | 237 → 272 |
| Laptop, VP9-444, 60 | 8.93 · 10.74 → 5.75 · 7.55 | **39.1 → 59.6** | 6.91 → 11.18 | 190 → 207 |
| Desktop, H.264, 30 | 7.70 · 13.21 → 7.67 · 10.86 | 29.9 → 29.9 | 7.71 → 7.75 | 285 → 286 |
| Desktop, VP9-444, 60 | 7.79 · 11.17 → 7.37 · 10.01 | 52.8 → 55.8 | 19.20 → 20.14 | 397 → 396 |

Where `=0` can't hold the rate, `=1` draws more because it encodes more frames. Per frame, across every row at both
sizes, the laptop pays 9–35 % more and the desktop 0–6 %.

#### macOS: the clock falls, and the request doesn't lift it

On MacBook-1 (M5 Pro, AC) all 28 rows are flat in frame time. At a 30 fps cadence at 1080p the request is flat in
package watts too: H.264 0.82 → 0.80 W above idle, VP9-444 1.81 → 1.81 W. The frame takes the same cycles on the same
kind of core, at about half the clock, so this is Linux's trap and not Windows'.

| H.264 row | ms p50, `=0` · `=1` | Clock, `=0` · `=1` | Cycles a frame | Instructions a cycle |
|---|---|---|---|---|
| 1920×1080, back to back at `--bench-fps 30` | 3.29 · 3.25 | 4.51 · 4.50 GHz | 31.1 M | 5.07 |
| 1920×1080, 30 fps cadence | **6.46 · 6.38** | **2.47 · 2.48 GHz** | 32.0 M | 4.92 |
| 1920×1080, 60 fps cadence | 3.65 · 3.65 | 3.72 · 3.71 GHz | 29.0 M | 5.17 |
| 3024×1964, 30 fps cadence | 9.59 · 9.60 | 4.49 · 4.50 GHz | 87.7 M | 4.86 |

Here the trap costs about 3 ms of latency and no frames: every 1080p row fits its period.

#### Windows: a hardware encoder's thread stays out

A default reaches every thread that asks, so the hardware encoders were measured before Windows' default moved: 0.4.197's
`encoder-smoke --encoder hardware --bench`, `=0` against `=1`, one process per row, 10 s arms at 1920×1080, on the same two
hosts. **Those hosts reach QSV only. NVENC, AMF, D3D12 and Vulkan are unmeasured.** The rule was set before the first
run: a hardware cell whose p50 or p95 rises, on a sign test at p ≤ 0.08, by at least 5 %, and by more than half the
rounds' own spread, keeps the default off every hardware encoder's thread.

| Host, what opened | 30 fps cadence, ms p50 · p95, `=0` → `=1` | 60 fps cadence |
|---|---|---|
| Laptop, `h264_qsv` | 10.54 · 11.13 → **10.02 · 10.55** | 10.48 · 11.05 → **9.52 · 10.11** |
| Laptop, `hevc_qsv` | 10.88 · 11.76 → **10.25 · 11.04** | 10.79 · 11.43 → **9.82 · 10.52** |
| Laptop, `av1_qsv` | 10.22 · 11.10 → **9.56 · 10.41** | 10.13 · 10.75 → **9.15 · 9.86** |
| Laptop, `vp9_qsv` | 22.88 · 26.30 → 22.32 · 25.98 | 22.87 · 25.18 → 22.32 · 24.77 |
| Laptop, `mf-h264` software, the control | 11.33 · 11.84 → 11.29 · 11.78 | 11.27 · 11.76 → 11.21 · 11.73 |
| Desktop, `h264_qsv` | 5.90 · 7.98 → 6.03 · 8.08 | 5.63 · 7.25 → 5.68 · 7.41 |
| Desktop, `hevc_qsv` | 5.70 · 6.70 → 5.83 · **7.31** | 5.46 · 6.48 → 5.50 · **7.11** |
| Desktop, `vp9_qsv` | 8.96 · 10.16 → 9.12 · 10.48 | 8.79 · 9.88 → 8.87 · 10.23 |
| Desktop, `mf-h264` software, the control | 5.21 · 7.13 → 5.28 · **10.73** | 5.19 · 6.19 → 5.38 · 7.22 |

- **`hevc_qsv`'s p95 rose 9–10 % on the desktop**, in all 12 pairs, against 1–3 % between rounds. That trips the rule, so
  a hardware encoder's thread keeps its old default (`EncoderOps::HARDWARE`, `encode/thread.rs:155`). `=1` still asks,
  which is how another backend gets its own read.
- **What that gives up is small.** A frame's work is on the GPU, so the laptop's `h264_qsv`, `hevc_qsv` and `av1_qsv` gain
  5–10 %, about 1 ms, and `vp9_qsv` 2 %. A software encoder doubled on the same host.
- ⚠️ **The control moved too, and the cause wasn't found.** `rtp:h264` opens Microsoft's software MFT on both hosts, and
  Media Foundation's worker never asks, so the request can't reach that encoder. Its p95 still rises in all 6 rounds on
  the desktop at 30 fps. So the rise isn't the encoder's own work, and arm order doesn't explain it. A session's hardware
  encoder thread hands frames off the same way the bench's does, so the control doesn't excuse `hevc_qsv`.
- ⚠️ **Media Foundation's worker looks caught by the trap above, and nothing asks for it.** On the laptop the software
  MFT took 5.24 ms p50 over a process's first 30 frames and 11.3 ms over a 10 s arm, at either setting of the switch. The
  desktop reads 5.6 and 5.2 ms. The first figure is one short run, so this is a lead and not a measurement.
- ⚠️ **Frames a second and watts don't speak for the encoder here.** The bench renders its scene on the asking thread, so
  `=1` speeds up the harness on every row: the laptop's control goes from 30.8 to 47.4 frames a second at a 60 target with
  its encode time flat. Set against that control, round by round, the laptop's hardware cells show no consistent change
  in energy a frame (0.82–1.12 times the control's ratio, five pairs each), and the desktop's rise 5–7 % at 30 fps and
  1 % at 60.

#### What the numbers recommend

| | Windows | macOS |
|---|---|---|
| `ROOMLERD_ENCODER_CLOCK`, a software encoder | **on**: twice the encoder on a hybrid laptop, almost free on a desktop | **off**: it changes nothing |
| `ROOMLERD_ENCODER_CLOCK`, a hardware encoder | **off**: 5–10 % on a laptop's QSV, `hevc_qsv`'s p95 up 9–10 % on a desktop, every other backend unmeasured | **off** |
| `ROOMLERD_SW_FPS_60` | off until a live read; the laptop reaches 60 at 1080p only with the request | off until a live read |
| 60 fps against 30, package watts | 1.5–2× | 2.7–3×, because the clock rises with the rate (H.264: 38 % → 46 % of a core, but 1.78× the cycles) |

The operator took these on 2026-11-02, leaving the hardware row to the arm above. They are the bench's numbers on one
host of each kind, and a live session can still move them: `ROOMLERD_ENCODER_CLOCK=0` gives back the old behaviour
without a release.

- **What is owed:** a live session on the laptop, which is also the proof that a session's encoder thread drops the
  way a bench process does; a laptop on battery; other machines; every hardware backend but QSV; and Media Foundation's
  worker, which would need an A/B on a build where it asks, and no release has one. Every run is in
  [FR-112 §9](fr/FR-112-software-encoding-at-60-fps.md#9-field-verification-log).

### OpenH264's runtime settings (FR-112 P2b)

Three facts about OpenH264 that the RTP pump now respects, the first two older than FR-112 and true of every
release before it:

| Fact | What went wrong | Now |
|---|---|---|
| The `openh264` crate creates the C encoder's state at the **first encode**, and `SetOption` before that answers `cmInitExpected` (4) | every session's first `set_bitrate` (the quality-derived target) was refused, recorded as applied, and never retried | early settings wait for the first frame (`Settings`, `encode/openh264_backend.rs:322`) |
| The crate sets layer 0's **max** bitrate to the construction bitrate, and OpenH264 refuses a target above the max (`cmInitParaError`) | no runtime raise past the construction figure ever took: not Quality=High, not REMB recovering | the max moves with the target: raised first, lowered after (`apply_runtime_bitrate`, `:216`) |
| OpenH264 budgets each frame's bits from its **frame rate**, and its keyframe period is counted in frames | at 60 fps a 30 fps budget per frame, and the 60-frame period put a keyframe every second | `set_frame_rate` hands it the rate the pump runs at, and the period follows to keep 2 s (`IDR_EVERY_S`, `:59`) |

The keyframe period was caught by CI: `tests/l4_latency.rs`'s replay cell assumes nothing but a replayed PLI cuts
a keyframe inside its answer window, and a keyframe a second did.

⚠️ **One slice stays.** Size-limited slices with threads measured 1.7× faster on an x86-64 laptop and **2.2×
slower** on the Asahi host, where openh264-sys2 builds no assembly either (it ships NASM for x86 only). Measure on
the host before changing it (FR-112 §2).

## Building the FFmpeg backend locally on Windows (FR-77 P0)

The `ffmpeg-encoder` feature links the **vendored** FFmpeg (static-md, LGPL,
minimal) — the same zip `release-agent.yml` fetches — so a local build must stage
that tree, not a system FFmpeg. `scripts/dev-ffmpeg-windows.ps1` does what the
workflow's "Fetch vendored FFmpeg" step does, on a dev box:

```powershell
pwsh scripts/dev-ffmpeg-windows.ps1          # download + verify + stage under C:\ffmpeg-pin, once
# in a vcvars64 / "x64 Native Tools" shell (bindgen wants MSVC's stdint.h):
Invoke-Expression (pwsh scripts/dev-ffmpeg-windows.ps1 -Env | Out-String)
cargo build -p roomlerd --release --features "full-hw,vp9-444,system-context,ffmpeg-encoder,overlay-l3,overlay-netstack,ssh-server"
.\target\release\roomlerd.exe encoder-smoke --encoder hardware --codec hevc
```

It stages FFmpeg under `C:\ffmpeg-pin\installed\x64-windows-static-md` and libvpx
next to it, rewrites the `.pc` prefixes, and provides `pkg-config.exe` (vcpkg's
`pkgconf` **with its `pkgconf-N.dll`**, renamed — what CI does). Three things the
first run on the dev box taught, all encoded in the script: the env must carry
`CMAKE_POLICY_VERSION_MINIMUM=3.5` (audiopus_sys' bundled libopus under CMake ≥ 3.31)
and `LIBCLANG_PATH` (bindgen); and **`FFMPEG_DIR` must stay unset** — with it,
`ffmpeg-sys-next` skips pkg-config and the `.pc`'s `-lvpl -ladvapi32 -lole32` never
reach the linker (LNK1120 with every `MFX*` symbol unresolved). The recipe needs
`ffmpeg-next ≥ 9.0`: the 8.1 crate does not link `vpl.lib` from the static tree on
native Windows at all, which is why the WSL route used to be the only proven one.
Measured on the dev box (RTX 5090 Laptop + Radeon 610M, 2026-09-07): incremental
build 3 min, `encoder-smoke --codec hevc` → `hevc_nvenc` PASS, the probe advertises the
same set as the shipped build. `-FfmpegRelease` / `-FfmpegAsset` pin any
published vendored build, which is also the rollback recipe. The FFmpeg **command
line** for experiments is a different thing: `winget install Gyan.FFmpeg` (a GPL full
build, never shipped) gives `ffmpeg -encoders` for a quick look at what a box's
drivers expose.

On Linux the same recipe is the release lane's: extract the `-minimal-vaapi-vulkan-h264dec-aac`
asset, rewrite the `.pc` prefixes, set `FFMPEG_DIR` / `PKG_CONFIG_PATH` /
`LD_LIBRARY_PATH` at the tree, and build with `--features ffmpeg-encoder,vp9-444`.
To drive one backend past the cascade on any host — a cell the vendor SDK
outranks there — `roomlerd encoder-smoke --name hevc_vulkan` (real bytes) and
`--reconfigure-sweep --name hevc_vulkan --codec hevc` (the FR-62 ladder) open
exactly that encoder, the same open the capability probe runs.
The Linux-only code (`encode/ffmpeg/vaapi.rs`) is linted by nothing on Windows —
run `cargo clippy … --all-targets -- -D warnings` under WSL before pushing it.

## Viewer decode paths

The browser probes per-codec **software and hardware** decode support and exposes
the render paths documented in [ui.md](ui.md#the-remote-desktop-viewer-useremotecontrolts):
`<video>` for the RTP track, and the data-channel path, one worker for every codec there
(`rc-dc-worker`; `rc-hevc-worker` and `rc-vp9-444-worker` until FR-135 R3). A third,
WebCodecs over RTP (`RTCRtpScriptTransform`, decoded in `rc-webcodecs-worker`), went
with FR-135 R13's second PR. Per-hop
timings (forward / decode / paint) are instrumented by `rc-hop-stats` and shown in
the opt-in diagnostics HUD. Decoder stats flow back to the agent and close the
rate-control loop.

## Input & audio (the non-video channels)

- **Input injection**: enigo (SendInput / XTest+uinput / CGEventPost) for the
  interactive session; a dedicated SystemContext backend injects from a
  `SetThreadDesktop`-bound thread for lock screen / UAC / pre-logon on Windows;
  keyboard-layout auto-switch matches the viewer's layout.
- **Audio**: opt-in per session — WASAPI loopback (Windows) or PulseAudio monitor
  (Linux) → Opus 48 kHz stereo in 20 ms packets on a sendonly track. macOS capture
  is not implemented.

## Appendix — why VP9 4:4:4 uses raw libvpx FFI

The `vpx-encode 0.6` wrapper hardcoded I420 (profile 0 = 4:2:0) and exposed
neither `g_profile` nor runtime bitrate — profile-1 bytes were unreachable, and
the default `g_lag_in_frames` (~25 buffered frames) meant no packets emerged on
first encode. `encode/libvpx.rs` therefore binds `env-libvpx-sys` directly:

- `vpx_codec_enc_config_default` then override `g_profile=1`,
  `g_lag_in_frames=0` (zero-latency), 8-bit depth, CBR, `kf_max_dist=240`;
- controls tuned for screen content: `VP8E_SET_CPUUSED` (speed),
  `VP9E_SET_TUNE_CONTENT=SCREEN`, `AQ_MODE=0`, `TILE_COLUMNS=2`,
  `FRAME_PARALLEL_DECODING=1`, `STATIC_THRESHOLD=100`, `NOISE_SENSITIVITY=0`;
- per-frame `vpx_image_t` built manually with three plane pointers
  (`VPX_IMG_FMT_I444`, zero chroma shift), `VPX_EFLAG_FORCE_KF` on the first
  frame and on keyframe requests, drained via `vpx_codec_get_cx_data`;
- runtime bitrate by mutating `rc_target_bitrate` +
  `vpx_codec_enc_config_set` (a no-op in the old wrapper);
- **FR-74 P3 — a worst-quality cap on direct transports**: `rc_max_quantizer`
  16 (q-index 64) via `Vp9Encoder::set_max_quantizer`, applied at encoder open
  and re-applied on every transport flip (relay keeps libvpx's 63). libvpx's
  one-pass CBR + screen tune treats every mouse-wheel notch of a text scroll as
  a scene change, resets q to 255 and walks it back ~7 q-index per frame, so a
  choppy scroll was rendered at the worst quality while spending a fifth of its
  target (measured offline against the real encoder, four rounds; spec §P3).
  The cap holds the notch frames at q 64; the steady scroll still refines to
  q 0 inside the budget and idle stays lossless. Env
  `ROOMLERD_VP9_DIRECT_MAX_Q` (63 = pre-P3).
- **#3472 — a frame fed again carries its own time.** libvpx's one-pass CBR
  reads its frame rate off the gaps between timestamps and grants each encode
  `target ÷ that rate`. The VP9 4:4:4 data-channel pump's idle keepalive
  re-encodes its last frame 60 ms after it (`IDLE_KEEPALIVE`, `peer.rs:4240`): the same
  `Arc<Frame>`, so the same `monotonic_us`. That repeated pts added no time
  and still took a grant, so a damage-gated screen spent about twice its
  target: 2.0–2.4× in the field, 1.76× at 800×600 and 2.05× at 1920×1080
  offline. `encode_sync` now stamps a frame whose pts is not after the last
  one with the last pts plus the time since the last encode (`refed_pts`,
  `agents/roomlerd/src/encode/charge.rs:52`). Offline the keepalive then
  costs what a frame with a pts of its own costs: 1.00× of the target at
  800×600 and 0.99× at 1920×1080, where a capture is coded at q 253 rather
  than borrowing its way to q 221. No pixels are copied. Pinned by
  `issue3472_repeated_pts_keepalives_hold_the_target`.
- **FR-148 P4b-6 step 6d — two temporal layers, when a switch asks.** The VP9
  4:4:4 data-channel pump's lanes own a switch, `Layering`
  (`agents/roomlerd/src/encode/layering.rs:27`, shared by its clones, off when
  made; `media_deadline::Pump::layering`,
  `agents/roomlerd/src/media_deadline.rs:1276`), and the pump hands it to every
  encoder it builds (`Vp9Encoder::with_layering`,
  `agents/roomlerd/src/encode/libvpx.rs:409`, at `peer.rs:5052`), so a rebuilt
  encoder keeps it. While it is on, frames alternate TL0 and TL1 from a key
  frame. A TL1 frame is asked with `VP8_EFLAG_NO_UPD_LAST`, `_GF`, `_ARF` and
  `_ENTROPY` (`TL1_FLAGS`, `libvpx.rs:947`): it refreshes no reference slot and
  stores no probabilities, and its packet is `EncodedPacket::discardable`
  (`agents/roomlerd/src/encode/mod.rs:1348`). A forced key frame takes the TL0
  slot and restarts the pattern, so no key frame is discardable, and a change of
  the switch lands on a key frame (D5, `libvpx.rs:824`). Error resilience goes
  on with the layering and off with it (`set_error_resilient`, `libvpx.rs:424`),
  because the slots are not the only link: a VP9 frame that is not error
  resilient takes motion-vector candidates from the frame decoded just before
  it, which for a TL0 frame is the TL1 frame a decoder that drops TL1 never
  saw. Without it the motion clip (text scrolling under a dragged window) decoded
  TL0 alone differently from frame 2 on and was refused as corrupt at frame 4,
  though libvpx's own `VPX_FRAME_IS_DROPPABLE` marked every TL1 frame; with it
  every TL0 frame decodes byte for byte the same with TL1 dropped, in both
  chroma forms (`tl0_decodes_the_same_without_tl1`, `libvpx.rs:2849`). The
  pump's `video-bytes` record sets bit 1 on a discardable packet
  (`encode::layering::record_bytes`, `layering.rs:263`, at `peer.rs:5492`), and
  its four shed arms ask a key frame only when a frame they shed is referenced
  (`layering.rs:274`; `peer.rs:5437`, `:5443`, `:5472`, `:5525`). The layers
  cost bytes: at equal quantizer the layered stream spends 1.72–2.46× the
  unlayered stream's bytes per frame on the clip's scroll, 1.41–1.47× on the
  dragged window alone and up to 4.33× on a full-frame pan; error resilience
  on an unlayered stream costs 1.14–3.43× by itself (`fr148_6d_layer_cost`,
  `libvpx.rs:3184`). Since step 6e only the lane's layering verdict turns the
  switch on, under `video_deadline=on`, where the path loses or queues; the
  encoder tells the switch whether it runs CBR, whether libvpx refused error
  resilience (its cached config then keeps the value libvpx holds, so a later
  rate change carries no refused value), and what each packet cost, for the
  verdict's facts and its line
  ([rate-control.md](rate-control.md#the-layering-verdict-fr-148-p4b-6-step-6e--the-vp9-pump-layers-where-the-path-loses-or-queues)).
  A build that is not CBR turns the switch off as it takes it, and a refusal
  turns it off at the refusal, before the next frame, as a new follower and a
  viewer that stops declaring `lanes` do where they are stored
  ([rate-control.md](rate-control.md#a-blocking-fact-turns-layering-off-where-it-is-stored)).
  Until the verdict turns the switch on, every frame is TL0 and nothing is
  marked.

- **On the encode stage (FR-135 R8 part 2, #5004, behind `encode_stage`, off by
  default).** The same `Vp9Encoder` serves the stage through `encode/stage_vp9.rs`:
  `VpxOpener` opens it at the plan's dims, rate and chroma, and `VpxBackend` keeps
  the layering, the motion boost and FR-74 P3's worst-quality cap. A dims change
  opens its replacement on the builder thread and is adopted at a frame boundary,
  where the old pump opened it inline and the frame waited out the open; an open
  that fails names `libvpx-vp9` in `rc:media-plan`'s trail instead of ending the
  pump in silence. The rate move stays in place (`set_bitrate`, no key frame), and
  an odd side opens at its even crop rather than dropping the frame. The cell
  itself does not change: `libvpx-vp9:yuv444` and `:yuv420` are the same cells,
  and `encoder_cells_deny` refuses them in `Vp9Encoder::new_with_fps_chroma`,
  which both paths open through
  ([rc-media-pipeline.md §14](rc-media-pipeline.md#part-2-the-vp9-444-loop-on-the-same-stage-5004)).

Bindgen (`vp9-444-bindgen` feature) generates bindings against system headers on
Linux/macOS; Windows links the vendored prebuilt libvpx.
