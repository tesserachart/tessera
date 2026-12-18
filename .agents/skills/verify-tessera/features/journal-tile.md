# Journal tile

The desk's Journal panel: today's net, its sparkline, the day's sentence and `Today’s page`, then today's trades.

## Sub-features

- `tile-head-wrap` keeps the figure, the sparkline, the sentence and `Today’s page` on one row while they fit. When the sentence does not fit beside `Today’s page`, it moves whole to its own line under the figure, the full width of the tile, and only a sentence wider than the tile ends in an ellipsis. The sparkline flows the same way.
- `tile-skeleton` shows the tile's skeleton, `status "Loading the journal"`, until the tool list and today's trades answer. Its first skeleton is an empty day's head, drawn by the same component and CSS as the loaded head, so on an empty day it matches the loaded tile at any width. A return visit draws the shape last shown.
- `tile-no-journal` says `The journal isn’t available here.` (the Journal page too) only once the tool list has no journal tools.

## How to get to it (user POV)

- `button "Add a panel here"` on any tab row, then `menuitem "Journal"`. The panel's `button "Maximise"` fills the desk with it, and the window's width then sets the tile's.

## Driving it

`../scripts/journal-tile.ts [evidence dir] [ui dir] [pr|main] [steps]` starts its own sim runtime and drives its own browser at @2x through a proxy on the page's socket. It holds `journal.list_trades`, mutes a topic or drops the journal tools from `tools.list`, then shoots each state. `steps` is a comma list of `widths`, `positions`, `ticket`, `no-journal`, `trades` and `light` (all by default); `light` switches to Light and repeats `no-journal` and `trades` there.

- **Widths.** The maximised tile at 377 and 241 CSS px (755 and 482 px stills): skeleton, loaded, and the skeleton of a reload, on an empty day, then after two Paper round trips (`Buy market`, `Flat`) in dark and in Light (Settings › Appearance › Light). `<label>-report.json` lists each head's height, its sentence, `sentenceTruncated` and `sentenceBelowFigure`: `sentenceTruncated` is false everywhere, the empty day's skeleton and loaded heights match at each width (36 and 56 px), and the sentence sits under the figure at 241 px.
- **Positions.** Flat, then the page's socket closed with the `positions` topic muted: the panel reads `Flat`, then `Loading…` in the same row.
- **Ticket with no account.** The `accounts` topic muted: hovering `Cancel`, `Breakeven` and `Reverse` shows `Connect an account to trade`.
- **No journal.** The journal tools dropped from `tools.list`: the tile at 377 px and the Journal page at 1600 px read `The journal isn’t available here.`, in dark and in Light.

## Gotchas

- The panel's content renders in dockview's `.dv-render-overlay`, not inside its `.dv-groupview`; query the overlay and shoot the group's box.
- Each launch ticket opens one page; the runtime prints the next on stdout.
