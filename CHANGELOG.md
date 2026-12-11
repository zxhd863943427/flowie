# Changelog

All notable changes to Flowie are documented in this file.

Each version's section becomes its [GitHub release](https://github.com/wesleyel/flowie/releases)
notes (`cargo xtask check-notes`). Release candidates (`X.Y.Z-rc.N`) are GitHub
prereleases. Each release candidate lists only what changed since the previous
candidate; the final release summarizes all changes from its candidates. The `flowie`
Homebrew cask follows the newest version, including candidates.

## [Unreleased]

### Changed

- **macOS**
  - **Separate DMG installers**: Mac releases now ship as separate Apple Silicon and Intel `.dmg` disk images instead of a universal `.zip`.

### Fixed

- **Updates**
  - **macOS auto-update**: In-app updates on Mac now pick the package matching your chip architecture and install directly from the `.dmg` disk image.
- **Browser**
  - **Upright math**: Formulas in the web version no longer draw numbers, brackets and operators in italics.
- **Windows**
  - **Quick capture border**: The floating quick capture window no longer shows a dark rectangular frame on Windows 10 or a doubled outline at the rounded corners.

## [1.2.3] - 2026-12-10

### Added

- **Updates**
  - **Auto-check**: Desktop and `flowie.org` check for new releases quietly in the background with an unobtrusive top banner.
  - **Release notes window**: Click the banner to read what's new—including any versions missed since your last update on open-source builds—and update in one click (or save and refresh in the browser).
  - **Mac App Store**: Store builds check the App Store directly and take you straight there to update.
  - **Settings & channel**: Settings → About lets you check anytime or choose whether to receive candidate builds.
- **Sidebar**
  - **Expand or collapse all**: Two buttons beside Outline in the sidebar open every level of the sidebar tree or close it back down, without changing the folds in your outline.
  - **Fold sections**: Click Starred or Outline in the sidebar to fold that section on its own; the sidebar remembers it after a restart.
- **Editor**
  - **One panel for every capsule**: Right-click a capsule, or press `F2` with the caret on it, to edit what it holds: a link's text and address, a page link's text (with a reset to the page title), a date with a month calendar, or inline code. Copy, unlink and unwrap sit underneath; `↩` applies, `Esc` cancels.
  - **Rename a tag everywhere**: Editing a `#tag` or `@mention` in the panel renames every use in the outline at once, shows how many it will change, and undoes in one step.
- **Images**
  - **Image panel**: Right-click an image to edit its caption, replace the picture, copy it, or save it as a file.

### Changed

- **Search**
  - **Breadcrumbs keep the search**: With text in the search field, clicking a breadcrumb moves to that level and keeps filtering by the same search instead of clearing it.
- **Editor**
  - **Folds undo together**: Expanding or collapsing several bullets in a row now undoes in one step, so ⌘Z reaches your last edit sooner.
  - **Capsules open on click**: Clicking a link, `#tag`, `@mention`, or date capsule opens or searches it whether or not you're editing that line; `⌥`-click selects a link instead, and `⌥`-double-click opens its edit panel.
- **Shortcuts**
  - **Easier fold levels**: On Mac and iPad, show 1–3 levels with `⌃1`–`⌃3` and expand everything with `⌃0`, instead of the three-key `⌘⌥` versions.

### Fixed

- **UI**
  - **Search field focus**: The header search field no longer shows a stray square frame around its rounded corners when focused.
- **Editor**
  - **Return inside mirrors**: Pressing Return on a bullet inside a mirror now puts the cursor on the new bullet instead of losing it.
  - **Undo folding by click**: Expanding or collapsing a bullet by clicking its arrow can now be undone and redone right away, even when no bullet was being edited.
  - **Formula baseline**: A short inline formula on a line of its own, such as a lone `$\cdot$`, now sits on the text baseline instead of floating near the top of the line.
- **Browser**
  - **Edge drag scrolling**: Dragging bullets toward the top or bottom edge in the browser version scrolls the page instead of freezing it.
  - **Option shortcuts on Mac**: In the browser on a Mac, shortcuts that use Option with a letter or digit, such as `⌘⌥K` for a link and `⌘⌥R` / `⌘⌥T` for reading and typewriter mode, work again.

## [1.2.2] - 2026-12-09

### Changed

- **Sync**
  - **Faster catch-up**: Large syncs no longer freeze the window, and remote text edits no longer jolt the current page.
  - **Less disk churn**: Synced outlines open faster, use less memory, and save batches in fewer steps.
  - **Pipeline fetching**: Catching up after time offline loads the next batch while the current one finishes applying.
- **Editor & Outline**
  - **Smooth local edits**: Creating, moving, deleting, and folding bullets on pages with mirrors stays fast without re-laying out the page.
  - **Outside edits**: Changes from an AI assistant, import, another window, or another device update only affected rows and keep your view steady.
  - **Wide pages**: Bulk-deleting, indenting, or moving hundreds of bullets in long lists is dramatically faster.
- **Performance**
  - **Large pages**: Opening or zooming into a page with thousands of bullets no longer causes prolonged redraws.
  - **Faster startup**: The desktop window opens faster when loading large outlines.
  - **Numbered lists**: Long numbered lists scroll smoothly on both desktop and iOS.
  - **Browser saving**: Typing in the browser saves once you pause instead of on every keystroke.
- **Search & Links**
  - **Live results**: Active search results update in place on outside edits and fold toggles without losing your scroll position.
  - **Quick Jump**: `⌘K` and `[[` suggestions stay fast after thousands of edits and search smoothly while you type.
  - **Lighter mentions**: `#`, `@`, and `[[` completions open faster and use less memory.
  - **Paged backlinks**: "Linked from" and "Mirrored in" show the first 50 entries with a button to load more.

### Fixed

- **Search**
  - **Date filters**: `date:`, `before:`, and `after:` are much faster on large outlines.
  - **Editing item**: The bullet you are editing appears in search results only if it matches (and stays visible while you edit from results).
- **UI**
  - **Windows Quick Capture**: Removed the square dark outline around the rounded Quick Capture panel on Windows 11.
  - **Agent scrolling**: Following an AI assistant's edits on a long page now scrolls all the way to newly written bullets.

## [1.2.1] - 2026-12-08

### Changed

- **Performance**
  - **Lighter outlines**: Large 250k-bullet outlines open faster and use ~100 MB less memory.
  - **Faster search**: Searching, `⌘K` Quick Jump, and `[[` suggestions respond faster while typing and stay fast after local edits.
  - **Instant splices**: Adding, deleting, reordering, folding, and undoing bullets on large pages updates only affected rows.
  - **Bulk operations**: Wide imports and permanent Trash cleanup run noticeably faster.

### Fixed

- **Editor**
  - **Math scrolling**: Moving or adding bullets below tall multi-line formulas no longer jumps the scroll position.
  - **Link cursor**: Stepping left or right past a `[[…]]` link next to a formula lands cleanly beside the link.
  - **Note selection**: Pressing `Shift+↑` / `Shift+↓` at the edges of a note stays inside the note.
- **Outline**
  - **Drag & drop**: Dragging single or multi-selected bullets stays smooth on huge outlines, auto-scrolls at edges, and cancels cleanly on `Esc` or right-click.
  - **Mirror drops**: Dropping or indenting under a mirror adds to its source and blocks invalid loops cleanly.
  - **Large outlines**: Single-row edits and animations stay smooth on 250k+ expanded rows.

## [1.2.0] - 2026-12-08

### Added

- **UI & Navigation**
  - **Command palette**: Press `⌘⇧K` (or `Ctrl+Shift+K`, or type `>` in `⌘K`) to search and run any command with keycap hints and live toggle states.
  - **Outline sidebar**: Toggle a resizable **Starred** and **Outline** tree with `⌘\` (`Ctrl+\`) without disturbing outline fold states.
  - **Child expansion**: Expand nested sub-bullets inline inside search hits and backlinks.
  - **Built-in themes**: 12 curated light, dark, and eye-care themes with live preview cards in Settings → Appearance.
- **Quick Capture**
  - **Global panel**: Press `⌘⇧Space` (or `Ctrl+Shift+Space`, tray menu, or `flowie --capture`) from anywhere to capture multi-bullet notes, formatting, math, `/` commands, and `[[` links without leaving what you're doing.
  - **Destinations**: Switch between Today's Journal, Home, and Starred, save in one step, or auto-keep drafts on dismiss.
- **Editor & Math**
  - **Templates**: Mark any bullet or subtree as a template with a custom name and `/` trigger, auto-expanding `{{date}}`, `{{time}}`, and `{{weekday}}`, and manage all templates from the Outline menu.
  - **Inline queries**: Write `{{query …}}` (or `/query`) to embed live, paginated search lists with interactive checkboxes.
  - **Capsules & aliases**: Click, right-click, hover-preview, or rename `[[…]]` links, `#tags`, `@mentions`, and dates inline; renaming a bullet keeps default links in sync.
  - **CJK trigger**: Typing `【【` in Chinese input methods opens `[[` link completion automatically.
  - **Focus modes**: Typewriter mode (`⌘⌥T`) centers the active line; Reading mode (`⌘⌥R`) prevents accidental edits.
  - **Copy plain text**: Press `⌘⇧C` (`Ctrl+Shift+C`) to copy bullets or subtrees without Markdown markers.
  - **Math alignment & warnings**: Left- or center-align display equations in Settings → Editor, with hover diagnostics on malformed formulas.
- **iOS**
  - **Themes & colors**: All 12 light, dark, and eye-care themes synced 1:1 with desktop, plus a Monday-first calendar and warm-paper palette.
  - **Rich editing**: Headings, to-dos, numbered lists, quotes, code cards, soft line breaks, seven text colors, live mirrors, images, SVG, and multi-select actions.
  - **Inline completions**: Full `/`, `[[`, `#`, and `@` completions (with desktop template names) and fault-tolerant formula rendering.
  - **Import & onboarding**: Supports Markdown, plain text, OPML, and `.flowie` packages, plus a concise first-launch interactive tutorial.
- **Desktop**
  - **CLI options**: Supports `--help` and `--version` with clear error reporting on invalid flags.

### Changed

- **Shortcuts & Menus**
  - **Symmetric pairs**: Standardized shortcuts across Jump/Commands (`⌘K` / `⌘⇧K`), Code/Math (`⌘E` / `⌘⇧E`), Today/Home (`⌘⇧T` / `⌘⇧H`), Reading/Typewriter (`⌘⌥R` / `⌘⌥T`), Folding (`⌘⌥1–3` / `⌘⌥0`), and Copy/Plain Copy (`⌘C` / `⌘⇧C`).
  - **Cleaner menus**: Grouped Text Color and Block Type into Format submenus, aligned keycap modifier order, and shared one unified icon set across menus and `/` commands.
- **Editor & Outline**
  - **Pills & math**: `#tags`, `@mentions`, and dates keep steady character widths while editing; formulas stay typeset until your cursor enters them and show errors only on broken parts.
  - **Link labels**: `[[` links pick concise concept names instead of cutting mid-word and compact long pills cleanly when not editing.
  - **Backlinks & breadcrumbs**: Clicking a backlink opens its parent page with the item highlighted; backlinks wrap across lines with Show more/less and hover previews.
- **Performance**
  - **Large outlines**: Faster `⌘K` jump, `#`/`@`/`[[` completion, incremental undo, bulk fold, and inline queries on 250k-bullet workspaces.
  - **Browser**: Smaller initial download with cached fonts and offline support.
- **iOS**
  - **Navigation**: Floating top bar, thumb pill (**Today**, **Up**, **Jump**), quick `+` capture, compact keyboard bar, `4×3` format grid, pinch-to-fold, and desktop-aligned hardware keyboard shortcuts.
  - **Adaptive iPad**: Switches smoothly between single-pane, centered column, and two-pane layouts.
- **Tutorial & Website**
  - **Hands-on tutorial**: Reorganized into Quick start, Interactive labs, Example setups, and Reference.
  - **flowie.org**: Unified bilingual guides, blog, downloads, changelog, and browser preview at <https://flowie.org>.

### Fixed

- **Editor**
  - **Multi-line paste**: Pasting multi-line text into quotes, notes, or equations keeps it inside a single bullet without breaking block types.
  - **Formulas & currency**: Incomplete equations no longer crash on blur, and `$5` prices beside formulas no longer swallow surrounding text.
  - **Inline editing**: Guarded code blocks against formatting/links, refined `***` and `$` toggles, and kept word movement safe across colored text and notes.
- **Outline & Search**
  - **Keyboard isolation**: Pressing `Enter` in palettes, `⌘K`, search, or export no longer splits bullets underneath; first `Esc` clears Settings search.
  - **Large selections**: Block selection (`⌘A`, `Shift+Arrow`) and search filtering stay stable on very large pages.
  - **Mirrors & completions**: Mirrors follow their source block type, completed branches stay consistently hidden unless queried, and date filters validate calendar dates cleanly.
  - **Zoom & scroll**: Returning up multiple levels restores earlier scroll positions cleanly without jumping.
- **UI & Platforms**
  - **Desktop UI**: Fixed Settings width, `← Back` placement, theme card truncation, high-contrast borders, dark-mode control contrast, and alignment across bars and gutters.
  - **Browser scaling**: Fixed 2x magnification and pointer offsets in high-DPI browser views.
  - **iOS UI**: Fixed safe-area clipping, keyboard bar alignment, 6-week calendar scrolling, Jump sheet headers, SVG labels, and theme contrast.

## [1.2.0-rc.1] - 2026-12-07

### Added

- **UI & Navigation**
  - **Command palette**: Search and run any command via `⌘⇧K` (or `>` in `⌘K`), with shortcuts shown in `/`.
  - **Outline sidebar**: Toggle a resizable **Starred** and **Outline** tree with `⌘\`.
  - **Child expansion**: Expand child bullets directly inside search results and backlinks.
  - **Built-in themes**: 12 curated light, dark, and eye-care themes in Settings → Appearance.
- **Editor**
  - **Templates**: Mark bullets or subtrees as templates with automatic date and time expansion via `/`.
  - **Embedded queries**: Render live search lists inline with `{{query …}}`.
  - **Focus modes**: Typewriter mode (`⌘⌥T`) and read-only Reading mode (`⌘⌥R`).
  - **Plain copy**: Copy text without Markdown markers via `⌘⇧C`.
  - **Math alignment**: Left- or center-align display equations in Settings → Editor.
- **iOS**
  - **First preview**: 12 synced themes, calendar picker, rich block types, inline completions, live mirrors, images/SVG, multi-select, import/export, and inline math.

### Changed

- **Shortcuts & Menus**
  - **Unified pairs**: Aligned cross-platform shortcuts (`⌘K` / `⌘⇧K`, `⌘E` / `⌘⇧E`, `⌘⇧T` / `⌘⇧H`, `⌘⌥R` / `⌘⌥T`, `⌘⌥1–3` / `⌘⌥0`, `⌘C` / `⌘⇧C`), Format submenus, and shared action icons.
- **Editor & Outline**
  - **Pills & math**: Steady-width `#tags`, `@mentions`, and dates; formulas expand only at the cursor.
  - **Backlinks**: Group by parent path and open in parent context with single-line snippets.
- **Performance & iOS**
  - **Large outlines**: Faster search, folding, and completion on hundreds of thousands of bullets; smaller browser download.
  - **iOS shell**: Floating navigation, quick `+` capture, `4×3` format grid, pinch-to-fold, adaptive iPad split view, and hardware keyboard shortcuts.
- **Website**
  - **flowie.org**: Unified docs, downloads, changelog, and browser preview at <https://flowie.org>.

### Fixed

- **UI & Platforms**
  - **Desktop UI**: Fixed Settings width, `← Back` placement, control contrast, alignment, and Chinese quotes.
  - **Browser scaling**: Fixed 2x magnification and pointer offsets in high-DPI browser views.
  - **iOS UI**: Fixed safe-area clipping, calendar grid, Jump sheet headers, and SVG dark mode.
- **Outline**
  - **Zoom & scroll**: Preserved scroll positions when zooming out and eliminated upward-scroll jumps on long paragraphs.

## [1.1.9] - 2026-12-06

Special thanks to [@zxhd863943427](https://github.com/zxhd863943427) for the detailed feedback, reproducible test corpora, and patient testing in [Discussion #34](https://github.com/wesleyel/flowie/discussions/34) that helped track down these edge cases and large-outline bottlenecks.

### Changed

- **Editor**
  - **Code paste**: Pasting multiline snippets into a code bullet keeps them in one bullet with indentation intact.
  - **Code export**: Markdown code blocks round-trip cleanly as single code bullets.
- **Performance**
  - **Fast open**: Large outlines show the first screen immediately while off-screen layout finishes smoothly.
  - **Live search**: Typing continuously in search updates cleanly without waiting for earlier queries.

### Fixed

- **Window & Navigation**
  - **Maximized state**: Windows closed while maximized reopen maximized cleanly.
  - **Quick Jump**: Arrow navigation stops cleanly at list ends and keeps selection visible after resizing.
  - **History**: Back and Forward restore your reading scroll position even when the cursor is elsewhere.
  - **Zoom out**: Returning to a parent keeps the bullet you left visible near its previous position.
- **Outline & Scrolling**
  - **Bulk fold**: Expand all / Collapse all runs faster on pages with thousands of siblings.
  - **Branch menu**: Expand/collapse below affects only selected branches.
  - **Scrollbar**: Wheel distance and scrollbar dragging stay accurate all the way through long outlines.

## [1.1.8] - 2026-12-04

### Added

- **Editor**
  - **Duplicate**: Press `⌘D` (`Ctrl+D`) or use Outline → Duplicate to copy selected bullets right below.
  - **Exit note**: Pressing `Enter` on an empty last line of a note starts the next bullet.

### Changed

- **Editor & Shortcuts**
  - **Quiet markup**: Inline Markdown markers and link URLs stay hidden until your cursor touches them.
  - **Shift-Enter**: Consistently inserts a line break inside bullets and notes (`⌥Enter` / `Alt+Enter` enters notes).
  - **macOS keys**: Trash moved to `⌘⌥⌫`, inline math to `⌃⌘M`, and Mirror to `⌘⌥⇧M` (restoring `⌘M` Minimize).
- **Appearance**
  - **New themes**: Added Catppuccin Latte, Gruvbox Light, Catppuccin Mocha, Tokyo Night, and High Contrast Light/Dark (replacing Paper, Midnight, and Black).
  - **Split swatches**: Theme dots show both background and accent colors at a glance.
- **Agents**
  - **Image folder**: AI assistants now attach images directly by path from your configured image folder.

### Fixed

- **Editor**
  - **Double stars**: Typing `**` stays visible until closed instead of disappearing as empty italics.
  - **Link toast**: Copying a bullet link now formats its count properly.
- **Navigation & Browser**
  - **Return scroll**: Going back or zooming out restores the prior page's scroll position and bullet.
  - **Browser data**: Settings → About accurately shows where the browser outline is saved.

## [1.1.7] - 2026-12-03

### Added

- **Appearance**
  - **Themes**: Pick separate light and dark themes, or click **New Theme…** to customize your own in `settings.json`.
  - **Fonts & sizes**: Choose UI, outline, and code fonts independently, with separate UI and outline font sizes.
  - **Theme accent**: Option to keep each theme's built-in accent color.

### Changed

- **Settings**
  - **Card layout**: Grouped tabs into Options and Integrations with search filtering and grouped setting cards.

### Fixed

- **macOS**
  - **Menu bar**: Text selection and typing no longer cause the menu bar or Window menu to flicker.

## [1.1.6] - 2026-12-03

### Changed

- **Performance**
  - **Smoother typing**: Typing stays responsive on large outlines without lag.

### Fixed

- **Editor & Outline**
  - **Undo crash**: Fixed crashes when undoing/redoing deletes or changes to the focused bullet.
  - **Outside changes**: Deleting or shortening the active bullet via sync, agent, or undo safely clears stale popups and cursors.
  - **Move / Mirror**: Canceling or emptying a move/mirror to a new page no longer leaves empty pages behind.
  - **Large selection**: Selecting thousands of bullets no longer slows down responsiveness.
- **Shortcuts**
  - **Macros**: Fixed macros that open What's New, undo behavior, and rollbacks.

## [1.1.5] - 2026-12-02

### Added

- **Navigation**
  - **Page keys**: Added `PageUp` / `PageDown` scrolling and `Home` / `End` line-edge selection across outlines, search, and settings.

### Changed

- **Settings & UI**
  - **Full-page Settings**: Settings now joins Back/Forward navigation history, with inline Retry and unsaved-change prompts on errors.
  - **Unified layout**: Consistent visual controls across pages and settings.

### Fixed

- **UI**
  - **Secondary pages**: What's New and Trash now follow Content width and Line spacing settings.
  - **Empty pages**: Clicking below the title on an empty page reliably starts a new bullet; scrolling reaches the very bottom cleanly.

## [1.1.4] - 2026-12-02

### Added

- **Images**
  - **SVG support**: Image bullets now store, display, copy, and sync `.svg` files.

### Changed

- **Editor**
  - **Image bullets**: Inserting an image while editing turns that bullet into an image caption; Backspace at the start reverts it.

### Fixed

- **Sync Server**
  - **Help flag**: Passing `-h` or `--help` to `flowie-server` prints usage cleanly and exits normally.

## [1.1.3] - 2026-12-01

### Added

- **Editor**
  - **Line spacing**: Choose Normal, Wide, or Relaxed outline spacing in Settings → Editor.

### Changed

- **Settings & Editor**
  - **Editor tab**: Moved Content width to Editor and turned the paragraph-Enter control into a compact toggle.
  - **Shift+Enter**: Moves trailing text into the start of the bullet's note cleanly.
- **iOS**
  - **Customize Toolbar**: Drag-to-reorder toolbar sections with distinct active-state icons.

### Fixed

- **Editor & iOS**
  - **Math baseline**: Aligned inline formulas with surrounding text across fonts and line spacing.
  - **iOS toolbar**: Prevented long titles from squeezing toolbar buttons into system overflow menus and applied toolbar changes immediately.

## [1.1.2] - 2026-11-30

### Changed

- **Sync & Docs**
  - **Self-hosting**: Prebuilt `flowie-server` container images make one-command self-hosted deployment easier.
  - **Docs & site**: Refreshed documentation and website guides.

### Fixed

- **Browser & macOS**
  - **CJK input**: Fixed duplicate first letters in browser Chinese input and aligned the candidate window with the cursor.
  - **macOS signing**: Enabled Developer ID signing and Apple notarization for releases.

## [1.1.1] - 2026-11-29

### Added

- **Sync**
  - **Docker setup**: Added `Dockerfile` and `docker-compose.yml` to run a persistent self-hosted sync server in one command.

### Changed

- **Editor & Appearance**
  - **Paragraph Enter**: Pressing `Enter` inside a paragraph adds a line break first, and `Enter` on an empty line starts the next paragraph (configurable in Settings → Editor).
  - **Default width**: Content width now defaults to **Medium**.
- **Browser**
  - **Native parity**: Browser app now renders the exact same desktop interface smoothly with local offline storage and sync.

## [1.1.0] - 2026-11-29

### Added

- **Sync**
  - **Self-hosted sync**: Sync outlines, images, stars, and saved searches across computers in Settings → Sync with conflict recovery and cloud status icon.
  - **iCloud sync**: Automatic Apple iCloud sync on Mac App Store builds (macOS 14+) across Mac, iPhone, and iPad.
- **Browser**
  - **Browser preview**: Run Flowie directly in any modern browser with offline access, local storage, math, images, import/export, and optional sync.
- **Desktop**
  - **System tray**: Windows and Linux windows can hide to the system tray on close instead of quitting (configurable in Settings → General).

### Changed

- **Sync & Storage**
  - **Status card**: Unified sync status view in Settings → Sync matching the top bar icon.
  - **Data upgrade**: One-time outline upgrade with automatic local backup for sync readiness (Flowie 1.0.x cannot open upgraded files).
- **Browser & Export**
  - **Live browser**: Smooth scrolling on long pages, live sync updates while typing, and responsive layouts across screen widths.
  - **Markdown code**: Code bullets export cleanly as code blocks so re-importing preserves them.

### Fixed

- **Linux**
  - **AppImage**: Launches cleanly on lightweight Linux desktops out of the box.
  - **Alerts**: Confirmation sheets wrap long messages cleanly.
- **Import & Scrolling**
  - **Markdown import**: Keeps code blocks intact and imports prose articles cleanly as paragraphs.
  - **Scrolling**: Editing text or folding deep trees keeps scrollbar sizing steady.

## [1.1.0-rc.2] - 2026-11-28

### Fixed

- **iCloud**
  - **App Store build**: Enabled the production iCloud setup required by App Store Connect.

## [1.1.0-rc.1] - 2026-11-28

### Added

- **Desktop & Sync**
  - **System tray**: Hide to tray on close for Windows and Linux.
  - **Self-hosted sync**: Multi-device sync with conflict copies and cloud status indicator.
  - **iCloud sync**: Built-in private iCloud sync for Mac App Store builds (macOS 14+).
- **Browser**
  - **Web preview**: Run Flowie offline in a browser with sync support when served alongside `flowie-server`.

### Changed

- **Sync & Storage**
  - **Status UI**: Simplified Settings → Sync status box and top bar indicator.
  - **Data upgrade**: One-time outline upgrade with automatic backup before enabling sync.
- **Markdown**
  - **Code export**: Preserves code blocks cleanly on export and copy.

### Fixed

- **Import & Scrolling**
  - **Markdown import**: Keeps code blocks and prose paragraphs accurate on import.
  - **Scrolling**: Fixed scrollbar height alignment across edits and deep folds.

## [1.0.1] - 2026-11-26

**Upgrading from a release candidate?** Export your outline as OPML or as a `.flowie` share package before updating, then import it into 1.0.1: a database from a candidate is kept aside as `flowie.sqlite.old-<timestamp>`, not upgraded. From 1.0.0 on, updates upgrade the database in place after backing it up.

### Added

- **Settings & Navigation**
  - **Shortcut search**: Search shortcuts by name (English too) or keystroke in Settings → Shortcuts.
  - **Jump top/bottom**: `⌘⌥↑` / `⌘⌥↓` (`Ctrl+Home` / `Ctrl+End`) scroll straight to the top or bottom of a page.
  - **Content width**: Narrow, Medium, or Full reading width in Settings → Appearance or `⌃⌘W` (`Alt+W`).
- **Editor**
  - **Chinese `/` trigger**: Typing `、` at the start of a word also opens the slash menu.

### Changed

- **UI**
  - **Appearance groups**: Grouped Settings → Appearance into Theme & Accent, Width, and Language.
  - **Top bar fade**: Rows fade smoothly under the top bar instead of clipping sharply.

### Fixed

- **Performance & Memory**
  - **Smooth folding**: Expanding or collapsing large subtrees no longer stutters or jumps to a far-away cursor.
  - **Accurate scrollbar**: Scrollbar thumb size and dragging reach the end cleanly without jumping.
  - **Leaner undo**: Multi-step undo uses far less memory on large imports.
  - **Trash reclaim**: Permanently deleting items or emptying Trash shrinks file size on disk.
- **Editor & Search**
  - **Scroll on Enter**: Adding a bullet at the bottom edge scrolls it into view.
  - **Paragraphs & code**: Enter in paragraphs keeps paragraph style; multi-line code paste stays code.
  - **Filtered copy**: Copying during a search copies only visible rows, and deleting hidden children reports the total count.
  - **Markdown headings**: Multi-level headings and blank-line paragraphs import with accurate outline structure.

## [1.0.0] - 2026-11-26

**Upgrading from a release candidate?** Export your outline as OPML or as a `.flowie` share package before updating, then import it into 1.0. Flowie preserves the old database as `flowie.sqlite.old-<timestamp>` and keeps its images beside it. Do not rename the old database over the new one.

### Added

- **Linux**
  - **Window chrome**: Native title bar support across desktops, draggable menu-bar title on GNOME Wayland, and `FLOWIE_X11=1` fallback.
  - **Linux builds**: Preview x86_64 AppImage and tar.gz bundles with desktop entry and `.flowie` association.

### Changed

- **Platforms & Journal**
  - **Platform tiers**: macOS is the primary release; Windows x64 and Linux x86_64 are previews.
  - **Stable Journal**: Today and calendar pages stay reliably linked even when renamed or restored.
- **Trash & Storage**
  - **Unified Trash**: Restoring a parent restores nested deleted items, deleting forever prompts once, and 30-day-old Trash items clear automatically.
  - **Safe upgrades**: Automatic backups before future upgrades, preserving earlier candidate files separately.

### Fixed

- **Desktop & Storage**
  - **Windows launch**: Windows packages run out of the box without extra installs.
  - **Open errors**: Unreadable or newer-version files never silently start empty—a clear banner protects the file on disk.
  - **File dialog hints**: Clear error prompts when a Linux desktop lacks a file picker.

## [1.0.0-rc.6] - 2026-11-25

### Added

- **Tutorial**: rewritten in three parts: a short Getting started, three examples to adapt (a project, a to-do list and reading notes), and a Manual with every feature, its lessons collapsed. The Images lesson shows an example image.
- **Pages**: the page title now scrolls with the page and collapses into the top bar. The path there then switches from the page's parents to a Home icon followed by the page and the parents of the topmost visible bullet, and the page's reference count moves next to the star. A title left half collapsed snaps open or shut when you stop scrolling.
- **MCP**: add the `batch` tool, which applies many `create`, `journal`, `update`, `complete`, `move` and `delete` operations in one call, all or nothing and as a single undo step. A `create` can carry a `key` so later operations in the batch can refer to the bullet it created.
- **MCP**: `read` and `move` accept `ids` to read several subtrees, or move several bullets in order, in one call.
- **macOS**: add a Window menu with Minimize, Zoom and Bring All to Front. macOS adds its own window items to it, including Fill, Center, Move & Resize, and moving the window to another display or an iPad.

### Changed

- **Search**: the search box rests as a search icon in the top bar and widens into the full box when you click it or press Find; it narrows back once you leave it empty.
- **Pages**: the top bar's path lines up with the page title and uses the same text color as the page.
- **macOS**: What's New is now only in the Help menu, not in the Flowie menu.

### Fixed

- **MCP**: a write that fails partway no longer leaves part of its changes behind, such as a journal page created for a `journal` call whose Markdown was invalid.

## [1.0.0-rc.5] - 2026-11-24

### Added

- **MCP**: add the `current` tool to report the active page, search filter, and focused or selected bullets, and accept `"current"` as a node ID.
- **MCP**: automatically focus bullets edited by an agent (jumping to their page, expanding collapsed ancestors and scrolling them into view), configurable under **Settings → Agent**.

### Fixed

- **Storage**: keep pending changes and retry after a database write fails. Flowie shows a save warning and asks for confirmation if you try to quit or close the window while changes still can't be saved.
- **Editing**: Backspace at the start of a bullet preserves its note when merging and leaves bullets with images or mirror links in place.
- **Images**: startup cleanup preserves old image files that are reused when you paste the same image again.
- **Trash**: entries with damaged or empty data are marked as unrestorable instead of showing a Restore button that does nothing.
- **Trash**: undoing a restore puts the bullets back in Trash instead of losing them. Delete Forever removes every entry for that bullet.
- **MCP**: `complete` on Home returns an error instead of crashing Flowie.
- **MCP**: `delete` checks every ID before deleting anything, so one bad ID no longer leaves earlier deletions half-applied.
- **MCP**: `create` removes the parent's only child as a blank placeholder only if it is an empty plain bullet. Images, mirrors and bullets with a note are kept.
- **MCP**: `read` and `open` with `today` or a date no longer create journal pages. They return an error when the page does not exist, so read-only mode never changes the outline.

## [1.0.0-rc.4] - 2026-11-24

### Breaking changes

- **MCP**: node IDs are now UUID strings or short hexadecimal prefixes; clients sending numeric IDs must update their requests.
- **Storage**: Flowie uses UUIDs for bullets. If the app opens an older database, it keeps the old file beside the new database as `<database>.old-<timestamp>`. Database initialization stops if moving the old file fails.

### Upgrade a database from RC3 to RC4

Quit Flowie and run the one-time migration tool before opening your RC3 database in RC4. The tool supports only `1.0.0-rc.3` → `1.0.0-rc.4` and is available only as an attachment to this release.

- **macOS (Apple silicon and Intel)** — unzip the tool, open Terminal in the extracted folder and run `./migrate-rc3-to-rc4 --replace "$HOME/Library/Application Support/Flowie/flowie.sqlite"`. [Download the macOS tool](https://github.com/wesleyel/flowie/releases/download/v1.0.0-rc.4/Flowie-1.0.0-rc.4-migration-macos.zip).
- **Windows (64-bit)** — unzip the tool, open PowerShell in the extracted folder and run `.\migrate-rc3-to-rc4.exe --replace "$env:LOCALAPPDATA\Flowie\flowie.sqlite"`. [Download the Windows tool](https://github.com/wesleyel/flowie/releases/download/v1.0.0-rc.4/Flowie-1.0.0-rc.4-migration-windows-x64.zip).
- If Flowie uses a different database, substitute its path. With `--replace`, the tool saves a backup next to it as `<database>.rc3-backup-<timestamp>`, including committed WAL changes. Keep the backup until you check your outline in RC4. To make a migrated copy instead, run the tool with the old and new database paths as its two arguments, without `--replace`.
- You can also export OPML from Home with nothing selected in the old app, then import it at Home in the new app. OPML from RC3 and earlier keeps text, order, hierarchy, notes, completion and block types. Recreate internal links and mirrors after importing. Stars, saved searches, Trash, fold state and image files are left out.

### Added

- **OPML**: preserve bullet IDs, mirrors and internal links in new exports. Readers that only use the standard `text` attribute display the mirror's source text. Importing again creates an independent copy, with links and mirrors pointing to the corresponding copied bullets.
- **Settings**: add author name and author ID in General, and a device ID per outline database.
- **Sharing**: add Export as Package to save bullets and descendants as a `.flowie` file, with an option to leave completed bullets out.
- **Sharing**: open `.flowie` packages for preview and import into a chosen location; imported bullets keep their IDs, and importing again creates a copy.
- **Sharing**: mark imported package bullets unread and find them with `is:new`.
- **Sharing**: offer to update an imported package while preserving local changes; copied imports retain their update mapping.
- **Images**: attach one image to each bullet by pasting, dropping files or using Insert Image.
- **Images**: transfer image files with a `.flowie` share package or with Markdown and its accompanying `images` folder. OPML carries only the image type and caption.
- **What's New**: browse release notes as nested bullets. Edits last until the page closes. The page can open after an update and marks new versions.

### Changed

- **Identity**: give bullets random UUIDs and show short IDs over MCP.
- **Links**: list backlinks and mirrors in outline order.
- **Editing**: show internal links by label and move or delete the caret over a whole link.
- **Links**: preview a linked bullet's path, text, note and first children on hover.

### Fixed

- **OPML**: when duplicate IDs make a link or mirror ambiguous, import its text rather than pointing it at the wrong bullet.
- **Editing**: moving the caret between bullets keeps its visible column even when a link hides its destination.
- **Navigation**: closing Trash or What's New restores the previous outline selection; outline commands no longer act on the hidden page.
- **Images**: concurrent writes of the same attachment use separate temporary files.
- **Images**: store attachments in a separate folder per database so cleaning up one outline preserves the others' images.
- **Dependencies**: update `url` to 2.5.9 for the stack overflow in deeply nested `blob:` URLs reported as RUSTSEC-2026-0592.
- **Search**: restore the previous scroll position when clearing a search.

## [1.0.0-rc.3] - 2026-11-22

### Added

- **Formatting**: add text color shortcuts, ⌘⌃1 through ⌘⌃7 for red, orange, yellow, green, blue, purple and gray, ⌘⌃0 to clear and ⌘⌃C to cycle.
- **Window**: restore size, position, display and full-screen state when reopening, adjusting the window if its display is gone.
- **Platforms**: add Windows 10 and 11 (64-bit) release archives and support building Linux from source.
- **Window**: focus an existing Flowie window on a second launch, and keep MCP-started windows from taking focus.

### Changed

- **Shortcuts**: show configured shortcuts in hints, toasts and the tutorial using system notation.
- **Agents**: include `FLOWIE_DB` in MCP client configuration when using a non-default database.
- **Scrolling**: animate mouse-wheel scrolling smoothly.
- **Appearance**: improve the contrast between orange and yellow text in the light theme.
- **Releases**: publish GitHub release candidates as the latest version and offer them in the Homebrew cask.
- **Lists**: Enter continues a to-do or numbered list, while Enter on an empty item returns it to a plain bullet.

### Fixed

- **Navigation**: restore a bullet's previous scroll position when reopening it, including after restarting Flowie.

## [1.0.0-rc.2] - 2026-11-19

### Added

- **Releases**: include a universal macOS 13+ build archive with each GitHub release.
- **Installation**: add the Homebrew cask `brew install --cask wesleyel/tap/flowie`.
- **Outline**: add a bullet context menu for opening, folding, completing, starring, moving, mirroring, exporting and deleting bullets.
- **Scrolling**: add macOS overlay scrollbars to the outline, Trash, Settings, popovers, palette and menus.
- **Editing**: add Cut, Copy and Paste to the text context menu.

### Changed

- **Appearance**: update system and accent colors, menus, popovers, buttons, checkboxes, search field and toasts.
- **Dependencies**: use the current Zed GPUI snapshot through gpui-kit and skip unrecognized shortcut settings.

### Fixed

- **Editing**: support macOS Emacs-style editing shortcuts and allow changing them in Settings.
- **Editing**: snap mouse text selection to character boundaries.

## [1.0.0-rc.1] - 2026-11-18

Flowie 1.0.0's first release candidate, free software under GPL-3.0-or-later. The 1.0.0 release will also be available on the [Mac App Store](https://apps.apple.com/app/id6835913837).

### Added

- **Outlining**: zoom into each bullet as a page, with indentation, folding, moving, dragging and multi-selection.
- **Formatting**: add headings, to-dos, numbered lists, quotes, code blocks, plain text, bold, italic, strikethrough, highlights, text colors and links.
- **Math**: render inline `$…$` and display `$$…$$` LaTeX formulas natively with a live preview.
- **Links**: add internal links, backlinks and mirrors.
- **Tags**: add autocomplete for `#tags` and `@mentions`, plus clickable dates.
- **Journal**: create a page for each day and browse days in a calendar.
- **Search**: quickly open bullets, starred pages and saved searches, and filter by phrase, tag, person, to-do state, heading, note, date and recent changes.
- **Storage**: keep data in a local SQLite database without an account or cloud service.
- **Import and export**: support OPML, Markdown and text, including Workflowy exports, and keep deleted bullets in Trash for 30 days.
- **Shortcuts**: make every action customizable and include a built-in tutorial.
- **Appearance**: add light and dark themes, accent colors, English and Simplified Chinese.
- **Agents**: include an MCP server for assistants to read the outline and, when allowed in Settings, edit it.
- **Help**: add Send Feedback, the tutorial, Privacy Policy and Terms of Use.

### Security

- **Dependencies**: bundle SQLite 3.54.1 through rusqlite 0.43 to fix CVE-2026-119375.

[Unreleased]: https://github.com/wesleyel/flowie/compare/v1.2.3...HEAD
[1.2.3]: https://github.com/wesleyel/flowie/compare/v1.2.2...v1.2.3
[1.2.2]: https://github.com/wesleyel/flowie/compare/v1.2.1...v1.2.2
[1.2.1]: https://github.com/wesleyel/flowie/compare/v1.2.0...v1.2.1
[1.2.0]: https://github.com/wesleyel/flowie/compare/v1.2.0-rc.1...v1.2.0
[1.2.0-rc.1]: https://github.com/wesleyel/flowie/compare/v1.1.9...v1.2.0-rc.1
[1.1.9]: https://github.com/wesleyel/flowie/compare/v1.1.8...v1.1.9
[1.1.8]: https://github.com/wesleyel/flowie/compare/v1.1.7...v1.1.8
[1.1.7]: https://github.com/wesleyel/flowie/compare/v1.1.6...v1.1.7
[1.1.6]: https://github.com/wesleyel/flowie/compare/v1.1.5...v1.1.6
[1.1.5]: https://github.com/wesleyel/flowie/compare/v1.1.4...v1.1.5
[1.1.4]: https://github.com/wesleyel/flowie/compare/v1.1.3...v1.1.4
[1.1.3]: https://github.com/wesleyel/flowie/compare/v1.1.2...v1.1.3
[1.1.2]: https://github.com/wesleyel/flowie/compare/v1.1.1...v1.1.2
[1.1.1]: https://github.com/wesleyel/flowie/compare/v1.1.0...v1.1.1
[1.1.0]: https://github.com/wesleyel/flowie/compare/v1.1.0-rc.2...v1.1.0
[1.1.0-rc.2]: https://github.com/wesleyel/flowie/compare/v1.1.0-rc.1...v1.1.0-rc.2
[1.1.0-rc.1]: https://github.com/wesleyel/flowie/compare/v1.0.1...v1.1.0-rc.1
[1.0.1]: https://github.com/wesleyel/flowie/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/wesleyel/flowie/compare/v1.0.0-rc.6...v1.0.0
[1.0.0-rc.6]: https://github.com/wesleyel/flowie/compare/v1.0.0-rc.5...v1.0.0-rc.6
[1.0.0-rc.5]: https://github.com/wesleyel/flowie/compare/v1.0.0-rc.4...v1.0.0-rc.5
[1.0.0-rc.4]: https://github.com/wesleyel/flowie/compare/v1.0.0-rc.3...v1.0.0-rc.4
[1.0.0-rc.3]: https://github.com/wesleyel/flowie/compare/v1.0.0-rc.2...v1.0.0-rc.3
[1.0.0-rc.2]: https://github.com/wesleyel/flowie/compare/v1.0.0-rc.1...v1.0.0-rc.2
[1.0.0-rc.1]: https://github.com/wesleyel/flowie/releases/tag/v1.0.0-rc.1
