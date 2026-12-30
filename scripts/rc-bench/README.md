# rc-bench: pages a host shows for the remote-control benches

## `scroll.html`: text in motion, read at 1:1 (FR-167 R12 part 3, N15)

A page of small text that scrolls a whole number of pixels a frame, full screen, at the
display's own pixels. It paints its frame number into the bottom-left bench marker and its
speed into the bottom-right one, and draws its glyphs from a hash rather than a font, so every
pixel of every frame follows from those two numbers. A viewer in scroll mode rebuilds what the
page showed and scores what it decoded against it: SSIM over 8 × 8 blocks of luma, its mean and
its 5th percentile.

1. On the host, open `scroll.html` in a browser, as a local file (nothing is served). Add
   `?speed=8` for 8 px a frame (1–64, default 4). Press the button: the page goes full screen,
   draws its document and starts. Escape stops it. It starts only when it is the whole screen,
   and otherwise says why on the button: the viewer reads the text from the frame's top-left, so
   a page that starts lower would file a wrong score. On a MacBook with a camera notch, full
   screen puts the page below the notch band, so it refuses there: bench on a display without
   one.
2. Keep the host's display at its native mode and at 100 % or 200 %. At a fractional scale the
   browser may resample the canvas, and the text is no longer the model's.
3. In the viewer, set `localStorage['roomler-rc-bench'] = 'scroll'`, reload, and connect with
   input. Keep the stream at the host's own size: a scaled stream scores low.
4. About every ten seconds the viewer's console prints `[rc] bench N15 …`, and the same batch is
   filed as an `rc.ssim` record.

The page's model is mirrored by `ui/src/workers/rc-scroll-page.ts`, and
`ui/src/__tests__/workers/rcScrollPage.spec.ts` pins the two together, so change both or
neither. What the score means, the record's fields and how to mine them:
[docs/testing.md, Text in motion: the scroll page (N15)](../../docs/testing.md#text-in-motion-the-scroll-page-n15).
