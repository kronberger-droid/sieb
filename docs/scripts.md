# Scripts and modes

`--script SCRIPT` runs rofi's script protocol (`rofi-script(5)`), so rofi
scripts run unchanged:

1. sieb runs the script with no argument. What it prints is the first menu.
2. On a pick, sieb runs it again with the picked row as its argument. What
   that call prints replaces the menu.
3. A call that prints no rows ends sieb.

The first call may set menu options and print no rows: its menu opens
with an empty list, for a script that works on typed text alone, as a
calculator does. After a pick that is not so, since many rofi scripts
print their prompt before they look at what was picked.

The script sees why it was called in `ROFI_RETV` (0 initial, 1 a row, 2
typed text, 10 either picked with Ctrl+Enter, as rofi's first custom key,
11 to 19 picked with the menu's `custom-keys`, 20 a completion request,
see `complete` below),
the picked row's `info` in `ROFI_INFO`, and the menu's `data`
in `ROFI_DATA`. Each also exists as `SIEB_*`, and `SIEB_QUERY` holds the
query.

A script named without a slash is the file of that name in the current
directory when there is one, else a program on `PATH`.

sieb takes the keyboard right away, and its panel opens once the first
menu's first row is in, or empty after 150ms when the script takes longer.
What is typed in the meantime goes into the query.

A call that takes longer than 150ms shows as an ellipsis where the
counter is, until its menu is up. Enter does nothing while it runs.

A script that starts a long-running program has to detach its output,
since sieb waits for the script's stdout to close.

A call that is still printing rows when a pick or a mode switch replaces
its menu is stopped: the script gets SIGTERM and its stdout is closed. A
call that was picked and has printed nothing is left to finish, since it
may be acting on the pick.

## Rows and options

Rows and menu options use rofi's in-band syntax:

```
\0prompt\x1fpower           menu option
Shutdown\0info\x1fpoweroff  row with options
```

Supported row options are `info`, `meta` and `nonselectable`. Supported
menu options are `prompt`, `message`, `data`, `no-custom`, `keep-filter`,
`no-filter`, `complete`, `new-selection`, `markup-rows`, `custom-keys`
and `lines`.

A `message` too wide for the panel wraps, onto four lines at most.

`new-selection` counts rows from 0 and can come anywhere in the output.
Rows are shown as they arrive, so the selection moves once that row is
in, and to the last row if the script ends before it. Moving or typing
first keeps the selection where the user put it, and so does a query
that is already there when the menu appears. Given before the first
row, it also holds the menu back for up to 150ms while that row is on
its way, so a script that prints its rows in one go opens with the
selection in place instead of jumping to it.

`custom-keys` is sieb's own: up to nine keys, separated by commas, that
pick the selection like Enter but send `ROFI_RETV` 11, 12 and on, in the
order given, as rofi's `kb-custom-2` and up would. A key is `Control`,
`Alt`, `Shift` or `Super` joined with `+` to a single character or to
`Return`, `Space` or `Tab`: `Alt+u,Alt+Shift+p`. Letters need the Shift
they are written with. One key that does not parse leaves the whole list
unbound, so a typo cannot move the others onto the wrong number. The keys
apply to the menu that sets them, and win over sieb's own.

`lines` is sieb's own: the rows this menu's list has, in place of the
theme's `lines`. A two-row confirmation after a longer menu sets it so
the panel shrinks to fit. The next menu is back at the theme's.

`no-filter` is sieb's own: typing leaves the rows where they are and only
highlights the ones that match. Enter with text typed submits the text,
and with nothing typed picks the highlighted row, so it suits a list the
next command will act on.

`complete` is sieb's own too: once typing pauses, sieb runs the script
again with `ROFI_RETV` 20 and the query as the argument (and in
`SIEB_QUERY`), and shows the rows it prints in the message box. A row's
text is the label, its `info` the whole query Tab puts in, the text itself
when it has none. Repeated Tabs cycle through them, and Enter keeps the
one put in and closes the box rather than submitting. These calls run beside
the menu and never replace its rows or change its options.

A call with nothing to complete can say why with `message`, which shows
on one line where the completions would be, until the query changes: a
calculator names what is wrong with the expression so far. With rows
printed too, the rows win.

A script whose first line is `{"sieb": 1}` writes the rest as JSON rows
instead, in the same shape as [`--json`](dmenu.md#json) input.

## Markup

With `markup-rows` on, rows are Pango markup, the subset rofi scripts
use: `<b>`, `<i>`, `<small>`, `<big>`, and `<span>` with `weight`,
`style`, `size`, `foreground` and `alpha`, plus `&amp;`-style entities.
Rows match on their text without tags. Markup that does not parse shows
as written.

## Focus for launched apps

Calls after a pick get an `XDG_ACTIVATION_TOKEN` (and the same value as
`DESKTOP_STARTUP_ID`), so an app the script launches may take focus.

## Modes

Given more than once, `--script` makes each script a mode, like rofi's
`-modi`. Each takes an optional label, `LABEL:PATH`. Buttons under the
list show the modes by label, or by file name without one. A mode's label
is its prompt unless the script sets one.

```nu
(sieb --script apps:examples/launcher/drun.nu
    --script files:examples/launcher/files.nu)
```

Ctrl+Tab and Ctrl+Shift+Tab, Shift+Left and Shift+Right, or a click on a
button switch modes. The new mode starts with its initial call, and the
query carries over.
