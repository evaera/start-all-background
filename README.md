# start-all-background

Keeps the taskbar on top, except when a borderless window is sitting over it. Then it drops
the taskbar behind the window so the window covers it.

## Motivation
Borderless Gaming's "Hide Taskbar" feature creates some really bad input lag whenever the taskbar is toggled.
So this watches the foreground window and sinks the taskbar when the focused window has no
title bar, isn't owned by explorer, and overlaps the bar. Switch away and it goes back on
top. That's the whole thing.

## build

```
cargo build --release
```

## use

```
start-all-background            run it
start-all-background startup    run at login (also --remove, --status)
start-all-background restore    put the taskbar back on top and quit
start-all-background once        print what it sees for the current window
```

## license

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
