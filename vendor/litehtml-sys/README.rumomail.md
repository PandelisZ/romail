# litehtml-sys (vendored, patched)

RumoMail builds litehtml through this copy of
[`litehtml-sys`](https://crates.io/crates/litehtml-sys) instead of the one
on crates.io, wired in by `[patch.crates-io]` in the workspace
`Cargo.toml` (the `litehtml` 0.2.6 bindings crate still comes from
crates.io and links against this one). Everything else is as published.

- **Version:** 0.2.5 (crates.io), git `236452aa3374e8fc6c24db1933b8ec3d37f6b807`
  of https://github.com/franzos/litehtml-rs (`litehtml-sys/`)
- **SHA-256** of `litehtml-sys-0.2.5.crate`:
  `18887b1293b44d5ee4da0899dfbc7c408b048768c89f3414e9054add9372b6ed`
  (the checksum in `Cargo.lock` before the patch)
- The first commit adding this folder is the crate as published (minus
  `Cargo.lock`, `.cargo-ok` and `.cargo_vcs_info.json`); the patch is the
  diff after it: `git log -p -- vendor/litehtml-sys`.

## Licences

The crate is `MIT AND BSD-3-Clause AND Apache-2.0`:

| Part | Licence | File |
|---|---|---|
| The C wrapper and Rust bindings (`csrc/`, `src/`, `build.rs`; litehtml-rs by Franz Geffke) | MIT | declared in `Cargo.toml` (the published crate ships no separate licence file) |
| litehtml (`vendor/litehtml`, Yuri Kobets) | BSD-3-Clause | `vendor/litehtml/LICENSE` |
| gumbo (`vendor/litehtml/src/gumbo`, Google) | Apache-2.0 | `vendor/litehtml/src/gumbo/LICENSE` |

RumoMail's changes are under the same licences as the files they change.

## The patch: a layout deadline

litehtml's table layout is exponential in the nesting depth: each table
lays its cells out for their minimum, maximum and final widths, and every
nested table does the same inside each of those passes (about 3x per level;
2x when every table is `width="100%"`). A few kilobytes of tables nested 16
deep keep `document::render` busy for hours, and RumoMail 0.2.4 hung on such a
mail (one thread spinning in `render_item_table::_render` /
`render_item_block::_render`, the others waiting for the layout lock).

The patch adds a per-thread deadline:

- `include/litehtml/cancel.h`, `src/cancel.cpp` (new):
  `render_deadline_set(seconds)`, `render_deadline_clear()`,
  `render_deadline_expired()` and `render_cancelled()`. State is
  `thread_local`; once the deadline has passed `render_cancelled()` stays
  true until it is cleared. Nothing throws.
- Checks (marked `RumoMail patch`):
  - `render_item::render`: returns 0 at once (every nested layout goes
    through it);
  - `render_item_table::_render`: returns before the cell passes;
  - `render_item_block_context::_render_content`: stops walking children;
  - `render_item_block::_render`: no second content pass;
  - `table_grid::calc_table_width`'s shrink loop and `render_item_flex`'s
    cross-size loop (one pixel per step, which can take very long, or never
    end once the float stops changing): they stop.
- `csrc/litehtml_c.{h,cpp}`: `lh_render_deadline_set(double seconds)`,
  `lh_render_deadline_clear()`, `lh_render_deadline_expired()`, declared in
  the pre-generated `src/bindings.rs` too.
- `build.rs`: compiles `cancel.cpp`.
- Yielding layouts (layouts done ahead of time, in the background):
  `render_deadline_yielding(bool)` marks this thread's armed deadline as
  one that gives way, and `render_waiting_add(int)` counts layouts that do
  not give way and are waiting for the engine (process-wide, atomic).
  While that count is above zero, `render_cancelled()` turns true for a
  yielding layout (as if its deadline had passed) and
  `render_deadline_yielded()` says why; setting or clearing the deadline
  forgets both. C wrappers: `lh_render_deadline_yielding`,
  `lh_render_deadline_yielded`, `lh_render_waiting_add`,
  `lh_render_waiting`, declared in `src/bindings.rs` too.

Once it fires, `document::render` unwinds through ordinary returns in a few
steps (the stack is as deep as the nesting), leaving a half-laid-out
document that must only be destroyed. `rumomail_html::layout` arms the
deadline after it takes the layout lock, checks `lh_render_deadline_expired`
after each render, drops the document and returns `Error::TimedOut`; a guard
clears the deadline on every path (also on a panic). See
`crates/rumomail-html/src/lib.rs`.

To upgrade: replace this folder with the new published crate, commit that
alone, then re-apply the patch (`git show` the patch commit) and update this
file.
