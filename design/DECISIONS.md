# The runner's look: where it is stated, and what was decided

## Change a colour, a size or a typeface

The colours and typefaces in the table below are stated once, in
`design/language.dtcg.json`. design-kit compiles it into `src/design-system/` and
`design/compiled.json`, and `src/index.css` reads the compiled `tokens.css`. Many
components and some rules in `src/index.css` still write colours of their own. A
change in the source does not reach those. To change a value of the source:

1. Edit it in `design/language.dtcg.json`. A value the owner has chosen has the
   source `declared`. A value that only records what the app already showed has
   `in_use(<repo>@<commit>)`.
2. Once: `npm ci --prefix design/kit`.
3. `design/kit/node_modules/.bin/design-kit compile --root . --out src/design-system`
4. Commit the source and the compiled files together. Never edit a compiled file.

## Add a picture, an icon, a video or a font

1. Put a file the app ships in `public/media/<brand|icons|images|video|fonts>/`,
   and an original it does not ship in the same folder under `design/sources/`.
2. Add its entry to `design/assets.json`: what it is for, where it comes from,
   its licence, and whether AI made it.
3. `design/kit/node_modules/.bin/design-kit assets sync --root .` fills in its
   size and checksum.
4. `git add` the file, compile as above, and commit `design/compiled.json` too.

CI (`design-guide` in `ci.yml`) fails on a picture, icon, video or font that git
tracks and the list does not name.

## Colours and typefaces recorded on 2027-01-02

`src/index.css` had its own values, and most of them differed from the
`@qontinui/design-tokens` package. Each was written down as the app showed it,
with the source `in_use(...)`, which means: it ships, and nobody has decided it.
Where a value equals the package's, it points to the package (`declared`).

| In `src/index.css` | In the source | Shown | The package has |
|---|---|---|---|
| `--background` | `color.role.surface` | `#1F1A19` | `surface.canvas` `#111115` |
| `--foreground` | `color.role.text` | `#FFFFFF` | the same |
| `--primary` | `color.neon.cyan` | `#00D0FF` | `brand.primary` `#4A90D9` |
| `--secondary` | `color.neon.purple` | `#BF00FF` | `brand.secondary` `#8B6BB5` |
| `--accent` | `color.neon.green` | `#00FF6A` | `brand.success` `#4DB89D` |
| `--card` | `color.panel.card` | `#27272A` | `surface.hover` `#252529` is nearest |
| `--muted` | `color.panel.muted` | `#565C67` | none |
| `--muted-foreground` | `color.role.muted` | `#9CA2AB` | `text.muted` `#8A8A8A` |
| `--input` | `color.panel.input` | `#1F1F1F` | `surface.raised` `#1E1E22` is nearest |
| `--border` | `color.role.border` | white at 10 % | `border.subtle` `#2A2A30` |
| `--ring` | `color.focus.ring` | `#00D0FF` at 50 % | none |
| `--destructive` | `color.alert.destructive` | `#F37777` | `semantic.error` `#E5534B` |
| the page's typeface | `type.family.sans` | the device's own | Inter |
| `font-mono` | `type.family.mono` | the device's own | a similar list |
| the terminal's typeface | `type.family.code.terminal` | Cascadia Code, if the device has it | none |

`--background` was written `10 10 11`. Those look like the red, green and blue of
`#0A0A0B`, but `hsl()` reads them as hue, saturation and lightness, which gives a
dark brown. It was recorded as shown.

`index.html` keeps colours of its own: `#0A0A0B` with white text for the page,
`#00D9FF` for the line shown while the app loads, and `#FF6B6B` for an error at the
start. They must work when the app fails to load, so they cannot come from the
compiled file. `#0A0A0B` stays the background of `body` after that, but the app
covers all of it with the brown above, `color.role.surface`.

## Pictures recorded on 2027-01-02

The 53 originals of `icons/` moved to `design/sources/icons/`. Nothing in the app
reads them. The 16 files in `src-tauri/icons/` stay, because Tauri looks there.
Ten of those show Tauri's own logo, from its project template, and were never
replaced. No record says who drew the other pictures or under which terms, so
their `origin` and `licence` are `unknown`. Nobody has named a logo for the
runner, so it is `undecided`.

# Generated style guide: what the hand-written guide carried and where it went

`src/design-system/qontinui-runner.styleguide.uibridge.json` is `design-kit
compile` output of `design/language.dtcg.json` (kit `v0.5.0`). It replaced a
hand-written guide. This part records, per key and rule of that hand-written
guide, whether it is carried and why. Authored values cite notification
`3588ba69-6fc1-4b6a-9e9b-9d23729abc6f`.

## Tokens

| Hand-written key | Decision |
|---|---|
| `colors.*` (26) | Carried. Every key resolves from `@qontinui/design-tokens` at the same value. |
| `typography.fontSizes` xs 12, sm 14 | Carried under the package's names: `label` 12, `body` 14 (resolved). |
| `typography.fontSizes` base 16, lg 18, xl 20, 2xl 24, 3xl 30 | Carried as authored `type.scale.{base,lg,xl,2xl,3xl}`: the package scale lacks them and `typography.ts` renders them (`text-2xl` headings, `text-3xl` metrics). |
| `typography.fontFamilies` (Geist) | Not carried. The app does not show Geist. The source records the typefaces it does show (the table above). |
| `typography.fontWeights` | Carried as authored; `normal` is keyed `regular`, the package's name. |
| `typography.lineHeights` | Carried as authored; `normal` is keyed `body`. |
| `typography.letterSpacings` | Carried as authored. The hand-written guide wrote them in `em`; the generated guide renders them as px at a 16px font size, which is exact only at that size (an `em` letter-spacing scales with the element's own font size). No generated rule reads them. |
| `spacing` xs..xxxl | Carried as derived 4px multiples under the same keys. |
| `borderRadius` | Carried as authored, same values in px. |
| `shadows` none..xl | Carried as authored `space.depth`. |
| `shadows` glow-primary / glow-secondary / glow-success | Not carried. Their colour is the package's `color.glow.*` (identity); an authored shadow would restate it as a literal, and kit `v0.1.0` cannot alias a colour inside a shadow. The glow colours are in the palette. |
| `breakpoints` | Carried as authored. |

## Rules

The kit generates rules per role from the source: `palette-color`,
`palette-background-color`, `font-size-on-scale`, `heading-size-on-scale`,
`border-radius-on-scale` and the kit state-matrix rules. It has no way to state
a per-class rule, a height or a cursor.

| Hand-written rule | Decision |
|---|---|
| `text-color-compliance` | Replaced by `palette-color`. |
| `card-background` | Replaced by `palette-background-color` (any palette role, not `surface-raised` only). |
| `h1/h2/h3-typography` (size), `body-text-size`, `badge-typography`, `label-typography` (size), `font-size-range` | Replaced by `font-size-on-scale` and `heading-size-on-scale`, which are looser: any size on the scale, not one per element (`h1-typography` was exactly 24px), and the scale admits 11px (`caption`) and 32px (`display`), outside the old 12-30px `font-size-range`. The weight halves are not carried: the kit emits no weight rule. |
| `btn-border-radius`, `input-border-radius`, `card-border-radius` | Replaced by `border-radius-on-scale` (any declared radius, not one per class). |
| `btn-height`, `input-height` | Not carried: the source has no control-height group and the kit emits no height rule. |
| `btn-cursor-pointer`, `interactive-cursor` | Not carried: the kit emits no cursor rule. |
| `btn-font-weight` | Not carried: the kit emits no weight rule. |

Each "not carried" row is a kit follow-up (a control-height group, cursor and
weight rules), not a decision that the runner no longer wants the constraint.
