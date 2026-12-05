# Vendored winit 0.30.13 (patched)

Unmodified upstream source except for the two fixes below. Do not edit anything else
here; when a winit release contains them (0.31 already has the DPI fix), delete this
directory and the `[patch.crates-io]` entry in `../Cargo.toml`.

## Patch: finish an X11 drop that arrives before its file list

A source that starts its external drag late — Double Commander builds its own drag with
`uDragDropEx` and only calls `gtk_drag_begin`/`QDrag::exec` once the pointer has already
left its window — sends `XdndEnter`, `XdndPosition` and then `XdndDrop` in quick
succession. `XdndDrop` emitted `DroppedFile` only when the `SelectionNotify` that carries
`text/uri-list` had already been handled, and silently discarded the drop otherwise,
while still telling the source the drop was accepted. The drop is now remembered, the
list is asked for at drop time if no position had done that, and its paths are handed
over when the answer arrives; a drop whose list cannot be read says why on stderr
instead of vanishing.

Files changed:

- `src/platform_impl/linux/x11/dnd.rs`: `Dnd::pending_drop` remembers a drop waiting for
  its list; `parse_data` reads the list line by line, splitting on CRLF, LF or CR, skips
  comment lines, decodes each line separately, accepts `file:/path`, and keeps the
  entries that do resolve instead of failing the whole list.
- `src/platform_impl/linux/x11/event_processor.rs`: `XdndDrop` asks for the list and sets
  `pending_drop` when the result is not in yet, `SelectionNotify` hands the paths over,
  `XdndEnter` forgets a stale pending drop.

## Patch: apply the OS-suggested rect on Windows 11

Upstream bugs: [winit#4041](https://github.com/rust-windowing/winit/issues/4041),
[winit#4600](https://github.com/rust-windowing/winit/issues/4600),
[egui#7648](https://github.com/emilk/egui/issues/7648).

`WM_DPICHANGED` derived a "conservative" rect and then nudged it, pixel by pixel, onto
the monitor returned by `MonitorFromWindow`. At the time the message arrives the window
has not moved yet, so that monitor is the one being left, and the nudge drags the window
back onto it. The move produces another `WM_DPICHANGED`, which scales the window by the
DPI ratio again: dragging a window across a monitor boundary makes it jump around and
grow on every crossing.

Files changed (backport of [winit#4341](https://github.com/rust-windowing/winit/pull/4341)):

- `src/platform_impl/windows/util.rs`: added `WIN10_BUILD_VERSION` (read through
  `RtlGetVersion`, because `GetVersionEx` lies outside a manifest).
- `src/platform_impl/windows/event_loop.rs`: the conservative-rect + nudge path now only
  runs on Windows 10 (build < 22000). On Windows 11+ the rect Windows suggests in
  `WM_DPICHANGED` is applied as is, which keeps the logical size and the cursor anchor.

Verified with `cargo clippy --workspace --all-targets -- -D warnings` and
`cargo test --workspace` on Windows 11.
