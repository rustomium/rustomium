# Changelog

Changes to the rustOmium browser app. The `oxide-js` and `rustomium-webview`
libraries have their own changelogs and versions.

## [Unreleased]

## [0.2.0-beta.1] - 2026-12-31

The first public beta. Packages for Windows (installer and portable ZIP) and
Linux (AppImage).

### Fixed

- A tab with many frames of other sites could end with "Aw, Snap!" when many
  tabs were opened at once, for example on twitch.tv: a frame that shared the
  page's process opened a WebRTC connection or wrote to another window.
- A tab that plays videos could end the same way on a busy computer, for
  example on ikea.com.
- A worker could stop forever, very rarely, when an answer from the network or
  from IndexedDB came just as it went to sleep.
- The `load` event and the loading indicator wait for the frames of a page.
- Pages show the error page, texts and images that a frame gets as an answer.
- Boxes with `position: fixed` stay inside an ancestor's `clip-path`: on x.com
  the shimmer of loading avatars swept over the whole page.
- More event handler attributes work, and the developer tools show the errors
  of Content Security Policy and `integrity`.
- Numbers with units and currency names take the right plural ("1E4 bits",
  "1 million US dollars"). imdb.com showed only an error because of it.

### Security

- Linux: another program of the same computer could cut the browser off from
  D-Bus, which saved passwords and accessibility use (RUSTSEC-2026-0724 in
  `zbus`).

### Known issues

- The packages are not signed: Windows warns about an unknown publisher. There
  is no package for macOS yet.
- Pages with a lot of JavaScript are slower than in Chrome, and H.264 video is
  decoded on the CPU.
- Some sites that check the browser before they show anything do not open.
- Files that a page makes itself (`blob:` URLs, for example some exports)
  cannot be downloaded yet.
- Going back to or reloading the result of a posted form requests it again
  with `GET`; the form is not sent again.

## [0.1.0-alpha.20] - 2026-12-28

### Security

- **Content Security Policy Level 3** is enforced, in pages, frames and
  workers and through redirects, with reports; so are **Trusted Types**.
- **Subresource Integrity:** scripts, style sheets and fonts that do not
  match their `integrity` digest are refused. Also `Integrity-Policy` and
  signed responses.
- **`SameSite` cookies** follow the site that started a navigation: one that
  comes from another site carries no `Strict` cookies, and a frame of another
  site only gets `SameSite=None` ones.
- Requests carry the `Sec-Fetch-*` headers, and requests that are not `GET`
  their `Origin`.

### Added

- **Back and Forward at once:** pages you left are kept for a while and shown
  as they were, also across sites and with frames of other sites.
- **Pages may ask before they are left** (`beforeunload`), and hear that they
  are (`pagehide`, `unload`).
- **Forms that post into frames**, parent windows and new tabs, as sign-in
  and payment pages use them. A submission that is redirected to another site
  is sent once.
- **Animations:** Web Animations with groups, keyframes and events as
  specified, and scroll and view timelines (`animation-timeline`).
- **Picture-in-Picture** for videos, geolocation, and speech synthesis,
  `EyeDropper` and `IdleDetector` on Windows.
- **More Web APIs:** CSS Typed OM, `Observable`, XPath
  (`document.evaluate`), form-associated custom elements, ARIA reflection,
  `FontFace` and `document.fonts` on the fonts text is drawn with, more of
  CSSOM and of the SVG DOM, `unhandledrejection`, resource and navigation
  timing with the times of the network.

### Changed

- **Pages show sooner:** the first paint no longer waits for style sheets
  that scripts insert, for late web fonts or for all deferred scripts, and
  the next page of a site reuses its compiled scripts and style sheets.
- **Faster JavaScript:** calls, computed property access, array iteration,
  strings and `TextDecoder`; full garbage collections of a page run in small
  steps.
- **Less work for each frame:** layout, painting, filters, inline SVG and
  `getComputedStyle()` redo only what changed.
- **Less memory and idle work:** media is downloaded about 30 seconds ahead
  instead of completely, videos at rest free their decoder, and videos that
  play by themselves without sound rest while they are off screen.

### Fixed

- The hidden sign-in frame of live.com loaded a second copy of the page,
  which kept the processor busy.
- The loading indicator could stay for half a minute after a frame had been
  removed.
- `aspect-ratio` with percentage heights, the width of block-level buttons,
  the end of scrollable areas, `scrollIntoView()`, and `<base href>` in
  frames.

### Known issues

- Going back to or reloading the result of a posted form requests it again
  with `GET`; the form is not sent again.
- In frames, error responses and documents that are not HTML can stay blank.

## [0.1.0-alpha.19] - 2026-12-22

### Security

- **Full renderer sandbox restored on Windows.** In 0.1.0-alpha.18 the
  renderer processes ran with a weaker sandbox than intended: a system
  library needed by screen sharing was loaded at startup, which kept them
  from giving up access to the Windows graphics and window interface
  (win32k). If you use alpha.18, please update. Earlier versions are not
  affected.

### Changed

- **Pages finish loading sooner:** the loading indicator stops, and going
  back restores the scroll position, with the page's `load` event, instead
  of up to a second later when its scripts came to rest. DevTools clients
  get `Page.loadEventFired` at the same time.
- **Smoother animations:** animated colours and other inherited properties
  restyle only the elements they affect, and `backdrop-filter` (blurred
  overlays such as cookie banners) redraws only the part that changed
  beneath it; blurs are faster too. The start of ansa.it spends about 80%
  less time painting.

## [0.1.0-alpha.18] - 2026-12-20

### Added

- **AudioWorklet:** `audioWorklet.addModule()`, `AudioWorkletNode` and
  `AudioWorkletProcessor`, with processors running on their own audio
  thread. Also `MediaStreamAudioDestinationNode`,
  `MediaStreamTrackAudioSourceNode`, and the choice of audio output device
  (`setSinkId`, `selectAudioOutput`, `AudioContext.sinkId`).
- **Screen sharing (Windows):** `getDisplayMedia()` with a picker for a
  screen or a window, a sharing bar to stop it, `CaptureController`, and
  `MediaStreamTrackProcessor` to read the frames of a track. Tab and system
  audio capture are not available yet.
- **Recording and media processing:** `MediaRecorder` (WebM),
  `captureStream()` on canvas, video and audio elements, and WebCodecs
  (`VideoEncoder`/`VideoDecoder`, `AudioEncoder`/`AudioDecoder`,
  `VideoFrame`, `AudioData`).
- **Gamepads:** the Gamepad API, with XInput and Windows.Gaming.Input on
  Windows and evdev on Linux.
- **Files and sign-in:** the origin private file system
  (`navigator.storage.getDirectory()`), the file and folder pickers
  (`showOpenFilePicker`, `showSaveFilePicker`, `showDirectoryPicker`),
  Credential Management and Web Authentication (on Windows through
  Windows Hello, security keys and phones; not yet on Linux and macOS).
- **Clipboard and input:** `navigator.clipboard.read()`/`write()` with
  HTML, PNG and web custom formats, Touch Events and `touch-action`, and
  Pointer Lock.
- **More Web APIs:** the performance timeline (`PerformanceObserver`, paint
  timing, largest contentful paint, layout shifts, event timing, long
  tasks), `scheduler.postTask()`/`scheduler.yield()`, Web Locks, Media
  Session (with the OS media overlay), Screen Wake Lock, Web Share,
  `navigator.vibrate`, close watchers and invoker commands
  (`commandfor`/`command`), the HTML Sanitizer API (`setHTML`,
  `parseHTML`) and Trusted Types, the CSS Custom Highlight API,
  `CustomStateSet` and `:state()`, `@scope`, `field-sizing`,
  `scrollbar-gutter` and `-webkit-text-stroke`.

### Security

- **Saved passwords and cookies protected by the system keyring on Linux
  and macOS.** The keys that encrypt them are now locked with a secret kept
  in the Secret Service (GNOME Keyring, KWallet 5.97 or later, KeePassXC)
  on Linux and in the login Keychain ("rustOmium Safe Storage") on macOS,
  so copying the profile folder no longer gives them away. Existing profiles
  move over the first time the keyring is available. Without a keyring the
  keys stay in files only you can read, as before. If the keyring is locked
  or cannot be reached, saved passwords are unavailable for that session
  and nothing is deleted. `--password-store=basic` keeps the files only;
  `--enable-logging` says which store is in use.

### Changed

- **Faster JavaScript and WebAssembly:** JavaScript calls exported
  WebAssembly functions directly, also from optimized code, and indirect
  calls through a WebAssembly table no longer leave compiled code; regular
  expressions skip ahead faster to where a match can start and repeat
  single characters without saving a backtracking point for each one;
  `instanceof`, `Math` functions and loops over arrays take shorter paths;
  optimized code drops duplicate number conversions and computations.
  JetStream 2.2 is about 17% faster than on 2026-12-18 (35.9 to 42.1): its
  regex-dna test almost four times faster, ai-astar almost four times,
  the JSON and wasm `richards` tests 1.6 to 1.7 times; n-body is 8%
  slower. Speedometer about 2% faster.
- **Faster JSON, selectors and frozen objects:** `JSON.parse` and
  `JSON.stringify` handle lists of similar objects two to three times
  faster, `querySelector` with an attribute selector skips elements
  without reading their attributes, and objects made read-only with
  `Object.freeze` keep the fast layout of ordinary ones: reading them is
  about four times faster, copying them about five. Speedometer about 1.4%
  faster; its two plain JavaScript to-do tests 16 and 23%, the Chart.js
  test 8%.
- **Faster style and layout updates:** lines of text are laid out with
  fewer copies, and after a small change in a page the parts that did not
  change keep their layout results and are looked at less often.
  Speedometer about 2% faster; its rich-text editor test 6%, the news site
  tests 4 to 5%.

- **Faster start and page updates:** the GPU is set up on a thread while
  the first frames are drawn on the CPU, compilations no longer wait for
  the shared code stubs, `getElementById` and `#id` queries use an index,
  minor garbage collections no longer walk the whole DOM, and `:has()`,
  web font loads and stylesheets do less work after a change. The
  performance timeline only does work for what changed in a frame.

### Fixed

- WebRTC: data channels deliver everything sent before `close()` and send
  at full speed; connections notice a peer that went silent (ICE consent
  freshness) and report "disconnected" after 5 seconds; the ICE state stays
  "new" until a remote candidate is known.
- Recovering from a lost GPU device no longer crashes the browser, and
  `data:` URLs with spaces open as typed.

## [0.1.0-alpha.17] - 2026-12-17

### Changed

- **Faster memory allocation:** the allocator hands out freed memory again
  in address order instead of following a chain of blocks that have left the
  processor's cache, and keeps memory that is in constant use a little
  longer before returning it to the system. Speedometer about 13% faster,
  every test in it 4 to 24%. Peak memory during Speedometer is about 3%
  higher; with ten pages open memory grows by less than 2%.
- **Faster property reads in JavaScript:** compiled code calls getters
  written in JavaScript directly, and looks up `obj[key]` with string keys
  and `hasOwnProperty` in its cache without calling the engine's runtime.
  Speedometer about 2% faster; its rich-text editor test about 9%, React
  and Vue tests about 3 to 6%.

## [0.1.0-alpha.16] - 2026-12-16

### Changed

- **Faster JavaScript in web apps:** newly created functions run their
  compiled code from the first call, objects, arrays and closures are
  cheaper to create, and `Array.prototype.concat` and string-keyed reads
  (`obj[key]`) take a fast path. Speedometer about 3% faster in total, in
  two steps of 2.4% and 0.9%.

### Fixed

- **JavaScript errors could skip their `catch`:** in hot code, an error
  thrown while reading or writing a property in a small function called
  inside `try` could miss the caller's `catch` and `finally` blocks, or
  run the wrong ones. `for…of` loops could also fail to close their
  iterator. Present since 0.1.0-alpha.10.

## [0.1.0-alpha.15] - 2026-12-15

### Changed

- **Faster JavaScript start-up tier:** on x86-64, functions now first
  compile with a new template baseline compiler that is much quicker than
  the previous one. Speedometer about 2% and JetStream about 1.5% faster.
- **Faster pages that edit lots of text and run hot JavaScript:** text is
  shaped a word at a time from a cache, compiled code reads prototype
  getters and polymorphic properties directly, and common built-ins
  (`push`, `hasOwnProperty`, `Map.get`, …) take a fast path. Speedometer
  about 2% faster again; its rich-text editor test about 25% faster.
- **Faster DOM-heavy pages:** setting `innerHTML` on large lists, and
  lists rebuilt many times between frames, no longer restyle the whole
  page, and layout no longer walks every box to find the scrollable size.
  Speedometer's ES6-Webpack test is about 10% faster, Lit about 8%,
  observable-plot about 4%, Backbone about 3%, NewsSite about 2%.
- **Much shorter garbage-collection pauses:** full collections now mark
  in small steps between scripts, and dead objects are freed lazily. On
  JetStream the longest full-collection pause drops from about 280 ms to
  about 17 ms, and the longest pause of any kind to under 40 ms. The code
  of finished scripts is also freed in small slices instead of all at
  once (pauses of up to about 140 ms now take about 5 ms), and memory freed
  after a peak is given back to the system.

### Fixed

- A garbage collection while an iterator was being closed after an error
  (in `Map`, `Set`, `WeakMap`, `WeakSet`, `Object.fromEntries`, iterator
  helpers and `Promise` combinators) could free the pending exception.

## [0.1.0-alpha.14] - 2026-12-12

### Added

- **Printing:** Ctrl+P, the menu's "Print…" and `window.print()` open a
  print preview (`rustomium://print`) over the tab. It shows the pages
  and settings: destination, pages, copies, layout, paper size, pages per
  sheet, margins, scale, headers and footers, background graphics,
  colour and two-sided printing. The preview updates on every change.
  - The tab's current document is printed as it is, with form input and
    changes made by scripts, instead of being loaded again. `@media
    print`, `@page` size and margins, page breaks (`break-before`,
    `break-after`, `break-inside`, orphans and widows) and repeated table
    headers apply, and `beforeprint` and `afterprint` fire.
  - Save as PDF writes vector PDFs. Text can be selected and searched,
    fonts are embedded, and links work. Before, every page was an image.
  - System printers on Windows, on Linux through CUPS, and on macOS.

### Changed

- **Faster JavaScript:**
  - Calls from compiled code to common built-ins (`hasOwnProperty`,
    `Object.is`, `Array.isArray`, `Math.round`, `isNaN`) and to other
    native functions are cheaper.
  - `typeof`, `for`-`in`, object and environment allocation, and calls of
    bound functions are faster.
  - Property access with computed keys and `===` between strings are
    faster.
  - Getters and setters read from prototypes with several shapes are
    faster: JetStream's richards and raytrace by 10-16 %.
- The optimizing JavaScript compiler compiles about a quarter faster. It
  keeps the slower, fully optimized settings only for numeric loops.
- Session history keeps at most 50 entries per tab, like other browsers,
  and saves only what changed. Pages that call `pushState` or change the
  hash often no longer slow down.
- Local-time `Date` methods are about three times faster.

### Fixed

- Pages with small blurred boxes (`backdrop-filter`) loaded and painted
  slowly and used a lot of memory. GitHub's repository page took 10 s and
  1.4 GB; it now takes 0.2 s and 0.1 GB.
- An image given a new source counts as loading until the new image
  arrives, and images kept only by an `onload` handler are no longer
  dropped before their `load` event.

## [0.1.0-alpha.13] - 2026-12-11

### Added

- **CSS anchor positioning:** `anchor-name`, `position-anchor`, `anchor()`
  and `anchor-size()` in insets, sizes and margins, `position-area`,
  `anchor-center`, `@position-try` with `position-try-fallbacks` (also
  `flip-block`, `flip-inline`, `flip-start`) and `position-try-order`,
  `position-visibility` and `anchor-scope`. Popovers anchor to the button
  that opened them, elements with an `anchor` attribute to that element,
  and anchored boxes follow their anchor when it scrolls. Tooltips,
  dropdowns and menus placed this way used to end up in a corner.
  `CSSPositionTryRule` is in the CSSOM.
- **JavaScript:** `using` and `await using` declarations with
  `DisposableStack`, `AsyncDisposableStack` and `SuppressedError`;
  `import defer` and `import.defer()`, source phase imports
  (`import source`), `Promise.allKeyed()` and `Promise.allSettledKeyed()`,
  and `ShadowRealm`. `Atomics.wait()` blocks until it is notified or times
  out, and `Atomics.waitAsync()` and `Atomics.notify()` work across
  threads.

### Fixed

- Private fields and methods can no longer be added to non-extensible
  objects, and `Promise.try()` returns a promise of its own constructor
  as is.

## [0.1.0-alpha.12] - 2026-12-11

### Added

- **Line breaking:** `word-break` (`break-all`, `keep-all`, `break-word`),
  `line-break` (`loose`, `normal`, `strict`, `anywhere`) and
  `overflow-wrap: anywhere`, so long URLs, hashes and e-mail addresses
  break instead of overflowing their boxes. Soft hyphens (`&shy;`) show a
  hyphen when a line breaks there (none with `hyphens: none`), and `<wbr>`
  is a break opportunity.
- **CSS counters:** `counter-reset`, `counter-increment`, `counter-set` and
  `counter()`/`counters()` in `content`, with the scoping rules of CSS
  Lists 3 and the `list-item` counter (numbered headings, step indicators
  and custom list numbers used to render nothing). `<ol start reversed>`
  and `<li value>` follow the specification, `::marker { content: none }`
  removes the marker, and size containers keep counter changes inside.
- **CSSOM:** `insertRule()` and style sheets reject rules whose selector
  is invalid (CSS-in-JS libraries rely on this for prefixed selectors),
  `cssText` and `selectorText` are serialized as in other browsers
  (`b { color: green; }`), and `media` is a real `MediaList`
  (`mediaText`, `appendMedium()`, `deleteMedium()`). Rules in constructed
  style sheets report their real type, and grouping rules have
  `insertRule()`/`deleteRule()`. `::-webkit-` pseudo-elements no longer
  invalidate a selector list, as in Chrome.
- **Relative colours and `color-mix()`:** `rgb(from …)`, `hsl()`, `hwb()`,
  `lab()`, `lch()`, `oklab()`, `oklch()` and `color()` accept an origin
  colour with channel keywords and `calc()` (`oklch(from var(--brand) l c h
  / 50%)`), `alpha(from …)` is supported, and `color-mix()` follows the
  current grammar: the colour space is optional (Oklab), more than two
  colours can be mixed, and `none` channels carry over. Design-system
  palettes built this way used to drop the whole declaration.
  `getComputedStyle()` keeps the colour space of `color()`, `lab()` and
  similar values instead of turning them into `rgb()`.
- **Compositing effects:** `backdrop-filter` (and `-webkit-backdrop-filter`)
  blurs and filters what lies behind an element, clipped to its rounded
  border box, so frosted-glass navigation bars and dialogs no longer turn
  transparent. `mix-blend-mode` (all blend modes and `plus-lighter`, also
  inside `overflow: hidden`), `isolation`, `background-blend-mode` and
  `will-change` (stacking contexts and containing blocks, no layer
  promotion) are supported.
- **OpenType font features:** `font-feature-settings`, `font-variant` and its
  longhands (`tabular-nums` for prices and tables, small caps with a
  synthetic fallback, ligatures on and off), `font-variation-settings`,
  `font-kerning`, `font-optical-sizing`, `font-synthesis` and
  `font-language-override`. Features and variable-font axes reach shaping,
  metrics and drawing in the order of CSS Fonts 4, `@font-face`
  `font-feature-settings` and `font-variation-settings` descriptors apply,
  and variable fonts get automatic optical sizing.
- **Scroll snapping and smooth scrolling:** `scroll-snap-type`,
  `scroll-snap-align`, `scroll-snap-stop`, `scroll-padding-*` and
  `scroll-margin-*`. Carousels and full-page sections snap after wheel,
  keyboard and script scrolls, `scroll-behavior: smooth` and the `behavior`
  option of `scrollTo()`/`scrollIntoView()` animate, and script scrolls fire
  `scroll` and `scrollend`. Anchor links and `scrollIntoView()` honour
  `scroll-padding` and `scroll-margin`, so headings no longer hide under a
  fixed header. `overscroll-behavior-inline`/`-block` are supported.
- **Forms:** `submit` events are `SubmitEvent`s with `submitter` (React 19
  form actions, Turbo), `formdata` events fire for `new FormData(form)` and
  submissions, and forms submit in the page's encoding or `accept-charset`
  (searches on Shift_JIS, EUC-KR, GBK and windows-1251 pages used to send
  UTF-8). URLs in such pages encode their query in the page's encoding.
- **`inert`:** inert content loses focus, is skipped by hit testing and
  `elementFromPoint()`, and is left out of `Selection.toString()`.

- **Multi-column layout:** `columns`, `column-count`, `column-width`,
  `column-rule`, `column-span: all` and `column-fill`; content is balanced
  across columns and broken between lines and boxes, with `break-*`,
  `orphans` and `widows`. Hit testing and `getClientRects()` follow the
  columns.
- **`URLPattern`**, in pages and workers.
- **Navigation API:** `window.navigation` with its entries, `navigate()`,
  traversal and the `navigate` event with `intercept()` for single-page
  app routers; `pushState`, `location`, links, forms and `window.open()`
  go through it.
- **`document.startViewTransition()`:** runs the update callback and
  returns a `ViewTransition` (the transition itself is skipped, without
  animation).
- **Vertical writing modes:** `writing-mode` (`vertical-rl`, `vertical-lr`,
  `sideways-rl`, `sideways-lr`), `text-orientation` and
  `text-combine-upright: all`. Block flow, lines, floats, flex containers,
  form controls and orthogonal flows follow the writing mode, logical
  properties (`margin-block`, `inset-inline`, `block-size` …) map by it,
  and vertical text is drawn turned, with CJK and upright glyphs standing.
- **Grid:** `subgrid` in rows and columns, with the subgrid's items taking
  part in the parent's track sizing. `getComputedStyle()` returns the
  resolved track list (`grid-template-columns` in pixels, `repeat()`
  expanded), and grid values and shorthands are serialized as in other
  browsers.
- **`zoom`:** scales lengths of the element and its descendants;
  `getComputedStyle()` and `offset*`/`client*`/`scroll*` report unzoomed
  values, `getBoundingClientRect()` zoomed ones.
- **WebAssembly 3.0:** 64-bit memories and tables (memory64), tail calls,
  exception handling (`try_table`, `throw`, `exnref`, `WebAssembly.Tag`,
  `WebAssembly.Exception`, `WebAssembly.JSTag`), typed function references
  and garbage-collected structs, arrays and `i31ref` (WasmGC, used by
  Flutter, Kotlin/Wasm and Dart on the web). The WebAssembly spec tests
  pass completely. Functions that use references, GC or exceptions run in
  the interpreter for now.

### Fixed

- `justify-self` applies to block-level boxes in normal flow,
  `width`/`height: stretch` fill the containing block, and `scrollWidth`
  and `scrollHeight` are measured from the scroll origin of the box's
  writing mode and direction (negative margins at the start no longer
  count).
- Removing an iframe no longer keeps its window alive until the next timer
  when nothing listens for its `pagehide` or `unload`.
- Absolutely positioned children of flex and grid containers without
  explicit insets are placed where the container's alignment puts them
  (`justify-content`, `align-items`, `align-self`, reversed directions)
  instead of in the top-left corner, so badges, overlays and icons inside
  centred flex rows stay centred. `justify-self` and `align-self` apply to
  absolutely positioned boxes, a grid item's area is the containing block
  of positioned elements placed with `grid-area`, and the static position
  in a right-to-left parent starts at the right edge.
- White space between table rows or cells no longer creates empty
  anonymous rows or cells, and replaced elements with a table display are
  laid out as inline boxes.
- The client rectangles of a range that ends before a soft hyphen at a line
  break no longer include the drawn hyphen.
- Numbers assigned to numeric style properties from scripts
  (`el.style.gridColumn = 2`) are no longer ignored.
- `getComputedStyle()` returns the used values of `top`, `right`, `bottom`
  and `left` for positioned elements, in pixels, as browsers do: percentages
  are resolved, and `auto` sides of relatively positioned boxes are the
  opposite of the other side and those of absolutely positioned and fixed
  boxes are measured from the laid-out box (`"10%"` and `"auto"` used to come
  back as written). Scripts that `parseFloat()` these values (jQuery
  `.css('top')`, drag-and-drop and tooltip libraries) get numbers again.
- Changes made through a style rule's `style` (`sheet.cssRules[i].style`,
  also inside `@media`, `@supports` and `@layer`) reach the page: the
  declaration block used to be detached, so CSS-in-JS libraries that edit
  rules had no effect.
- `@font-feature-values` rules are kept in `cssRules` as
  `CSSFontFeatureValuesRule`, with their family list and feature values.
- A custom property whose value has an unmatched `)`, `]` or `}`, or a bad
  string or URL, is invalid and dropped, so an earlier valid declaration
  stays in effect.
- An animation started with `element.animate()` takes effect at once:
  `getComputedStyle()` right after `animate()` sees it (it used to show only
  from the next frame).
- Gradients in `getComputedStyle()` keep their colours' colour space
  (`color(srgb …)` is no longer turned into `rgb()`), leave out the default
  interpolation method and name corners horizontal side first
  (`to right bottom`).
- `CSSPageRule` has a working `style` with the `size` and
  `page-orientation` descriptors, and its margin rules are in `cssRules`;
  `@page` rules with invalid page selectors are dropped.
- A style rule's `style` drops invalid declarations, as a style sheet does.
- `contain` and `content-visibility` are parsed and computed, and style
  containment scopes counters.
- `{}`-blocks are allowed in declaration values (`--x: { a }`,
  `color: {var(--x)}`) where CSS Syntax allows them.
- SVG presentation attributes cover the full SVG 2 list.
- A removed iframe's document is unloaded in a task: `pagehide` and
  `unload` no longer run while the removal is still going on, and
  `pageshow` fires after `load`.
- `pushState()` in a frame changes the frame's URL, not the page's.
- `requestAnimationFrame()` time stamps no longer come out a few µs early.

## [0.1.0-alpha.11] - 2026-12-09

### Added

- **GPU process** (Windows, opt-in: Settings → Graphics, `--gpu-process`
  or `RUSTOMIUM_GPU_PROCESS=1`): rasterizing, compositing and presenting
  the page and the browser UI move into a sandboxed `--process-type=gpu`
  child (low integrity, its own 8 GiB memory cap) that draws into a child
  window of the browser window. Frames reach it through shared memory,
  and while something moves it paces them with the display's refresh
  (at most one frame per display frame). If it
  crashes or hangs the browser restarts it and repaints; a crash guard
  steps it down from any GPU to Direct3D 12 to the CPU, and after six
  restarts in two minutes the browser goes back to drawing itself on the
  CPU. `--in-process-gpu` forces the old path, which stays the default.

- **Private windows** (menu → New private window, Ctrl+Shift+N): their
  tabs get a profile partition of their own that lives in memory only —
  cookies, `localStorage`, IndexedDB, the Cache API, the HTTP cache, HTTP
  sign-ins and site permissions — with their own network service and
  storage service, so private and normal tabs never share a renderer or a
  cookie jar. Private windows record no history and no session-restore
  entries and neither save nor fill passwords; their downloads are saved
  to disk but listed only in private windows. Everything goes when the
  last private window closes. Sites blocked in normal windows (for example
  notifications) stay blocked there; sites allowed in normal windows are
  asked again, and nothing decided in a private window is kept. Private
  windows have a dark violet frame and a "Private" label, and tabs cannot
  be dragged between private and normal windows.
- **Bookmarks with folders.** The star in the address bar (or Ctrl+D)
  bookmarks the page and opens a dialog to rename it, pick its folder or
  remove it. The **bookmarks bar** (Ctrl+Shift+B) shows the bookmarks bar
  folder under the toolbar: folders open menus, a middle click opens a
  bookmark in a new tab, bookmarks that do not fit are in the » menu, and
  dragging a bookmark onto another moves it. The bookmark manager
  (`rustomium://bookmarks`) has the folder tree, search, rename, move, new
  folders, and delete with undo. **Import** from Chrome, Edge, Brave or
  Chromium (their `Bookmarks` file), Firefox (`places.sqlite`, read from a
  copy so Firefox may keep running) or any bookmarks HTML file; **export**
  to bookmarks HTML. The address bar suggests bookmarks. Bookmarks from
  earlier versions are moved to the bookmarks bar.
- Long text can end in an ellipsis: `text-overflow` (`clip`, `ellipsis` or
  a custom string, one or two values) cuts off overflowing lines in boxes
  that hide their overflow, removing whole characters and inline images
  that would sit under the "…" and putting it on the correct side in
  right-to-left text. A click on the ellipsis goes to the element it
  covers, and scrolling still reaches the hidden part.
- Paragraphs can be limited to a number of lines: `-webkit-line-clamp` with
  `display: -webkit-box`, and the newer `line-clamp`, `max-lines`,
  `block-ellipsis` and `continue` properties, hide everything after the
  last allowed line, end it with an ellipsis and shrink the box to fit.
  `display: -webkit-box` / `-webkit-inline-box` with `-webkit-box-orient`
  now lay out like the column flex boxes they stand for.
- Keyboard and mouse events answer `getModifierState()` (Control, Shift,
  Alt, Meta, AltGraph, CapsLock and the other UI Events modifier keys), and
  the legacy `initKeyboardEvent()` and `initCompositionEvent()` work.
- `moveBefore()` on elements, documents and fragments (with the move's
  validity checks; the node is still removed and re-inserted),
  `Document.parseHTMLUnsafe()`, `document.createNSResolver()`,
  `navigator.registerProtocolHandler()` / `unregisterProtocolHandler()`
  (arguments are checked as in other browsers; no handler is installed),
  `BeforeUnloadEvent.returnValue`, and the validity methods of `<object>`.
- `document.fgColor`, `bgColor`, `linkColor`, `vlinkColor` and `alinkColor`
  read and set the `<body>` element's colour attributes, and
  `document.customElementRegistry` / `element.customElementRegistry`
  return the window's `customElements` registry instead of logging
  "not implemented" warnings.
- **Registered custom properties** (`@property` and
  `CSS.registerProperty()`): a registered property has its initial value
  wherever it is not set, does not inherit when registered with
  `inherits: false`, and a value that does not match its syntax is
  ignored like an invalid declaration. Typed values compute
  (`<length>`, `<length-percentage>`, `<color>`, `<number>`, `<integer>`,
  `<percentage>`, `<angle>`, `<time>`, `<resolution>`, transforms,
  identifiers, `|` alternatives and `+`/`#` lists): `2em` is inherited as
  pixels and `getComputedStyle()` shows the computed value. `font-size:
  var(--x)` where `--x` is a registered length in `em` is a dependency
  cycle and is ignored, as the spec says. `@property` rules appear in
  the CSSOM as `CSSPropertyRule`. Sites built with
  Tailwind CSS v4 get their borders, shadows, rings, translations and
  gradients back (its utilities combine variables that only `@property`
  gives values). Registered properties are not animated or transitioned
  yet.
- `hyphens` and `-webkit-hyphens` are parsed and computed (no automatic
  hyphenation yet), so `@supports (-webkit-hyphens: none)` is true as in
  other browsers.

### Security

- **Windows renderers can no longer make win32k system calls** (the
  window manager and GDI in the kernel, a frequent target for sandbox
  escapes): `rustomium.exe` loads `user32.dll`, `gdi32.dll` and the DLLs
  that pull them in only when the browser process needs them, and
  renderer processes turn win32k off before they run any page code. If a
  machine cannot start renderers that way, the sandbox drops this layer
  first; `RUSTOMIUM_WIN32K_LOCKDOWN=0` turns it off.
- **macOS: child processes start from "deny everything"**: the Seatbelt
  sandbox of renderers, media, network and capture processes now denies
  everything not explicitly allowed, instead of allowing everything but a
  few denials. Renderers and media processes may only read system
  libraries and use the shared memory and sockets they get from the
  browser — no network, no system services, no other files. The network
  service may reach the network, resolve names and check certificates but
  writes nothing; the capture process may use microphones but not the
  network. `RUSTOMIUM_SEATBELT_LEGACY=1` restores the old profiles for
  diagnosis.

- **The Linux sandbox has been checked on a real kernel** (not only in
  CI): renderers and media processes run in their own user and network
  namespaces under Landlock and the seccomp filter, pages render the same
  as without the sandbox, and no system call they need is refused. Where
  a layer cannot apply — for example where the distribution restricts
  unprivileged user namespaces — `--enable-logging` now says which one
  and why, and the others stay in force.

### Fixed

- **Dates in formats such as x.com's were rejected**: JavaScript only
  understood the standard ISO date format and the browser's own date
  strings, so dates like `Sun Dec 08 12:00:00 +0000 2026` (the format of
  x.com's data), `12/08/2026`, `2026/12/08 12:00` or `2026-12-08 12:00:00`
  became "Invalid Date", and pages failed with "RangeError: Invalid time
  value". Dates are now read the way Chrome reads them.
- **Rules added by scripts could vanish**: a style rule a page added
  with `insertRule()` that left a bracket, string or comment open
  swallowed every rule added after it, as the rules were parsed together.
  On sites styled from script (such as x.com) parts of the page rendered
  later could lose their styles, for example toolbar icons drawn
  hundreds of pixels wide. Each added rule is now parsed on its own, as
  in other browsers.
- **rustOmium crashed at start on macOS**: its memory allocator used a
  lock that itself allocates on macOS, and assumed 4 KiB memory pages
  (Apple Silicon has 16 KiB), which could wipe live memory. It now uses a
  lock of its own and whole system pages. A process exiting while other
  threads held the allocator's locks could also hang on Linux and macOS;
  it now waits at most 100 ms.

- **WebAssembly compilation threads on Linux ran at normal priority**
  inside the sandbox (lowering their priority was refused), competing
  with the page; they now yield to it again.

- **Test automation's `open` left the address bar focused** in a window
  started without a URL, so End, Page Down and the arrow keys sent after it
  edited the address bar instead of scrolling the page. `open` now behaves
  like typing the address and pressing Enter.

- **Idle pages kept the GPU busy**: animations that change nothing on
  screen — of `visibility: hidden` boxes, of boxes scaled to nothing
  (`scale(0)`, now not drawn at all as CSS Transforms requires) —
  no longer draw a new frame every display frame, and the browser window
  no longer repaints every two seconds while a page sits idle.
- **A strip of the scrolled rows showed above sticky headers** in
  scrolled boxes at fractional display scales (150 %): box edges are now
  snapped to whole device pixels instead of whole CSS pixels, and the page
  is drawn at a whole device pixel under the toolbar, so the box's clip
  and the header meet with no seam.
- **The star bookmarked and unbookmarked the page in one click**, and a
  click into the address text toggled the bookmark too.
- **Private windows suggested pages from the normal history** in the
  address bar. They now suggest bookmarks only.
- **DevTools clients waiting for `DOMContentLoaded` hung** (Puppeteer's
  and Playwright's default wait) on pages that finished loading at once,
  common for small pages with `--headless`.
- **Crash at start on some Intel GPUs** (access violation in `igvk64.dll`):
  on Windows the GPU now uses D3D12 only, as other browsers use Direct3D
  there; the Vulkan driver is no longer loaded unless `WGPU_BACKEND=vulkan`
  asks for it. Before, those machines needed `--disable-gpu`.
- **Pages never rendered when started from cmd or PowerShell** (tabs died
  with exit code `0xc0000142`): sandboxed processes no longer receive the
  console handle; their log output is forwarded through a pipe instead. A
  sandboxed process that cannot start is now logged, and retried once with
  a slightly weaker sandbox.
- Setting a shorthand such as `-webkit-line-clamp` from script replaces
  the values of its individual properties that were set before.
- DOM methods the browser does not implement are no longer offered to
  pages: they used to exist and throw "NotSupportedError" when called, so
  feature checks such as `if (element.setHTML)` took the wrong path and
  the page's script stopped (for example React apps calling
  `event.getModifierState()`).
- `document.characterSet` (and `charset`, `inputEncoding`) reports the
  encoding the page was actually decoded with (from the byte order mark,
  the HTTP `charset`, or `<meta charset>`), in frames too, instead of always
  "UTF-8".
- Media queries follow three-valued logic: an unknown feature or a value a
  feature does not take (`(grid: 2)`, `(color: 1.5)`, a negative ratio,
  `(overflow-block = scroll)`) makes the query false even under `not`,
  instead of matching `not all and (unknown)`. Ratios accept `calc()`.
- Stylesheet CSSOM: misspelt at-rules, invalid `@custom-media` rules and
  invalid `@property` rules are no longer listed in `cssRules`, and
  `insertRule()` rejects them.
- A sticky box whose containing block is its overflow scroller stays
  within the scroller's content again (`top: 200px` in a 100px scroller
  no longer pushes it below the content).
- `element.innerText` and `outerText` return the text as it is rendered
  instead of the raw text content: white space is collapsed as on screen,
  `<br>`, blocks and paragraphs become line breaks, table cells are
  separated by tabs and rows by newlines, `text-transform` is applied, and
  hidden content (`display: none`, `visibility: hidden`, `<script>`,
  `<style>`, closed `<details>`) is left out. Setting `innerText` or
  `outerText` turns line breaks into `<br>` elements, and setting
  `outerText` replaces the element itself.

### Changed

- **Only what changed is drawn again.** Windows keep their last frame and
  re-rasterize only the regions a frame changes (up to four rectangles,
  through transforms, clips, scrolling, sticky and fixed boxes and effect
  outsets; videos always), with the GPU process and without it, on the
  GPU and on the CPU; frames that change nothing are not drawn or
  presented. A small animation such as Wikipedia's pulsating dot redraws
  about 0.1–0.2% of the window per frame instead of all of it. Anything
  unusual (first frame, resize, scale, errors, more than half the window)
  draws the whole frame. `RUSTOMIUM_SHOW_DAMAGE=1` tints the regions
  drawn; `RUSTOMIUM_FULL_REDRAW=1` turns it off.
- **Animations nobody can see produce no frames**: CSS animations of
  boxes outside the viewport, clipped away by `overflow`, under
  `visibility: hidden`, opacity 0 or a `scale(0)` sleep until their next
  keyframe or until a scroll or layout change could show them (their
  timeline keeps running).

- **Settings save on their own**: `rustomium://settings` has no Save
  buttons any more, as in Chrome and Firefox. Checkboxes and the search
  engine list save when they change, text and number fields (custom search
  address, downloads location, cache size) when they lose focus or on
  Enter. Each control shows "Saved" or, for an invalid value, an error next
  to it (a live region, so screen readers announce it) and the value is not
  saved; the page stays where it was instead of reloading. Settings that
  need a restart (Graphics → "Draw windows in a separate GPU process") say
  "Restart rustOmium to apply" once they differ from what the running
  browser uses, and the Graphics line now describes this run ("Currently: a
  GPU process (pid N) draws the windows …") instead of always adding
  "Takes effect when rustOmium is started again". Actions (Clear data,
  Allow a site, Use the graphics card again) stay buttons; with
  `--disable-javascript` each section falls back to a Save button.

- **Scrollable boxes scroll smoothly while the page is busy**: wheel and
  touchpad scrolling of `overflow: auto` / `scroll` boxes (chat panes,
  sidebars, code blocks, app layouts that scroll a `<div>` instead of the
  page) is now done by the browser, like page scrolling: the box moves in
  the next frame even while scripts run, and the page then gets its
  `scroll` event and the new `scrollTop`. At a box's end the wheel goes on
  to the enclosing box or the page; `overscroll-behavior: contain` stops
  it there, and within one wheel gesture the wheel stays on the box it
  started on instead of moving on mid-gesture. Sticky headers inside such
  boxes (a table's `<th>` row, list section titles) stay in place while
  the browser scrolls them. These boxes now have scrollbars like the
  page's (they widen under the pointer; `scrollbar-width: thin` / `none`
  and `scrollbar-color` are honoured, `overflow: hidden` has none): drag
  the thumb or click the track to scroll. Arrow keys, Page Up/Down, Space,
  Home and End scroll the box holding the focused element or the one last
  clicked in, then the enclosing boxes and the page at their ends; text
  fields keep their keys. Boxes with a `wheel` listener that can cancel
  the event are still scrolled by the page's renderer on the wheel (not on
  scrollbars and keys); so are boxes with sticky content under a
  `transform` or a `background-attachment: local` image, and boxes inside
  frames. `RUSTOMIUM_INPUT_LOG=1` logs the offsets the browser sends.
- **Large WebAssembly modules start much sooner**: creating a module now
  validates it and returns; its functions are compiled in the background
  (at most four threads, below normal priority) and when first called,
  small ones first as quick baseline code that optimized code replaces
  shortly after. MediaPipe's 15 MB hand-tracking module instantiates in
  about 0.24 s instead of 1.9 s, and the virtual theremin's first hand
  detection comes about 0.9 s earlier. `OXJS_WASM_LAZY=0` compiles
  everything up front as before.

## [0.1.0-alpha.10.1] - 2026-12-07

### Changed

- **WebAssembly runs faster**: compiled code no longer checks memory bounds
  on every access (guard pages catch out-of-bounds accesses on Windows and
  Linux x64; `OXJS_WASM_GUARD_PAGES=0` turns this off), and loops poll an
  interrupt flag instead of counting steps (`OXJS_WASM_FUEL=1` restores the
  counter). The wasm sieve, matmul and fib kernels are 13–28 % faster.
- **JavaScript array loops run faster** (JSIR stage (e), bounds and ranges):
  bounds checks of typed and ordinary arrays move out of loops, overflow
  checks that range analysis proves unnecessary are removed, and misses on
  ordinary arrays deoptimize instead of calling back into the interpreter.
  JetStream gaussian-blur is twice as fast, navier-stokes 1.8×, SunSpider
  numeric tests about 10 %. `OXJS_IR_RANGES=0` / `OXJS_IR_DENSE=0` turn it off.

### Added

- **Relaxed SIMD** (WebAssembly `relaxed_simd`, including fused multiply-add)
  in the validator, the interpreter and the compiled tier, with Chrome's
  x86-64 results; every relaxed spec test passes.
- **`clip-path` basic shapes**: `inset()`, `rect()`, `xywh()`, `circle()`,
  `ellipse()` and `polygon()` with reference boxes, clipping painting, hit
  testing and fixed-position descendants.

### Fixed

- CNN's header ad no longer covers the news when scrolling: sticky boxes
  stick to the viewport rather than the root element, and fixed boxes under
  `html { overflow-x: hidden }` paint at their place in the stacking order.
- `--content-only` screenshots show the page where it scrolled itself.

## [0.1.0-alpha.10] - 2026-12-07

### Added

- **WebAssembly SIMD is compiled**: functions using `v128` (the fixed-width
  SIMD instructions) now run as native vector code instead of in the
  interpreter. MediaPipe hand detection went from about 7–9 s to about
  0.1 s per frame; every official SIMD spec test passes on the compiled
  tier. `OXJS_WASM_SIMD_JIT=0` turns it off.
- **WebGL on `OffscreenCanvas`** (WebGL 1 and 2, on the main thread and in
  workers, including canvases from `transferControlToOffscreen()`), the
  `bitmaprenderer` context, `transferToImageBitmap()`/`convertToBlob()` for
  WebGL, and WebGL `toDataURL()` (it was blank). Past 16 contexts the
  oldest is lost (`webglcontextlost`) instead of refusing the new one.
- `HTMLVideoElement.requestVideoFrameCallback()` /
  `cancelVideoFrameCallback()`, for file and camera videos.
- **Pointer capture**: `setPointerCapture()`, `releasePointerCapture()`,
  `hasPointerCapture()`, `gotpointercapture`/`lostpointercapture`, with
  pointer (and mapped mouse) events retargeted to the capturing element
  (three.js OrbitControls and other drag handlers work).
- `EventSource`, and `fetch()` response bodies as streams fed as the
  network delivers them (long-lived and server-sent responses work).
- A built-in PDF viewer (FEA-010): `application/pdf` responses (and `.pdf`
  files) open in the tab instead of downloading, unless the server sends
  them as attachments. PDFs are parsed and interpreted in the sandboxed
  renderer process with [hayro](https://github.com/LaurenzV/hayro)-interpret 0.9
  (pure Rust; embedded Type 1/CFF/TrueType/Type 3 fonts, the 14 standard
  fonts, CJK CMaps, JPEG/JPEG 2000/JBIG2/CCITT images): pages near the
  viewport are rendered at the device scale as they scroll into view.
  A toolbar under the address bar shows the title, the page (type a number
  to jump), zoom out/in, fit to width and a download button; find in page,
  text selection and copy work through an invisible text layer.
  Password-protected, damaged and oversized (over 256 MB) files show an
  error page. PDFs inside pages (`<embed src>`, `<object data
  type=application/pdf>`, `<iframe src>`) show the viewer in the frame with
  its own toolbar (previous/next page, page n / N, zoom out/in, fit to
  width, download); `navigator.pdfViewerEnabled` is true and
  `navigator.plugins` / `mimeTypes` list the HTML standard's fixed
  "PDF Viewer" plugins. Pages are drawn as vectors by the compositor
  (paths, glyph outlines, images, clips, gradients, opacity and soft
  masks, even-odd clips, the sixteen blend modes, tiling patterns and
  pattern-painted stencils recorded as display lists), sharp at any zoom
  and reused across zoom levels; only pages too large to keep as vectors
  are drawn into an image by our CPU renderer (`RUSTOMIUM_PDF_VECTOR=0`
  does that for every page). hayro's own rasterizer, and the crates only
  it used, are no longer linked into the browser.
- SVG filters: the `filter` property with `<filter>` elements (filter
  region and primitive subregions, `filterUnits`/`primitiveUnits`,
  `in`/`in2`/`result`, `SourceGraphic`/`SourceAlpha`, linearRGB and sRGB
  working spaces) and all filter primitives, from `feGaussianBlur` and
  `feDropShadow` to `feTurbulence`, `feDisplacementMap` and the lighting
  filters; the CSS filter functions (`blur()`, `drop-shadow()`,
  `grayscale()`, …) and `url()` references to SVG filters also apply to
  HTML elements, and `filter` animates. Filters are drawn on the CPU and
  cost nothing to pages without them. SVG `textPath`, `textLength` /
  `lengthAdjust` and `foreignObject` (HTML content inside SVG), with their
  DOM interfaces. WPT `css/filter-effects` reftests pass 234 of 374 (was
  164).
- Asymmetric Web Crypto: RSASSA-PKCS1-v1_5, RSA-PSS and RSA-OAEP, ECDSA and
  ECDH on P-256, P-384 and P-521, Ed25519 and X25519 in `crypto.subtle`
  (key generation, raw/SPKI/PKCS #8/JWK import and export, signatures,
  encryption, key wrapping and key agreement), on pure-Rust RustCrypto and
  dalek crates. `CryptoKey`s can be structured-cloned: posted to frames and
  workers and stored in IndexedDB, non-extractable ones included. WPT
  WebCryptoAPI passes 26177 of 26179 subtests (was 16179 of 25862).

### Changed

- **Canvas shadows, filters and composite operations are fast**: they
  draw through layers bounded to what the command can reach, not the
  whole bitmap (`fillText` with `shadowBlur` 4: 6.8 → 0.04 ms; a
  shadow-heavy sequencer page went from 231 to 12 ms per frame).
- Faster restyles (var() substitutions, ancestor matches and SVG hints
  kept by what they read) and faster optimized JavaScript (inlined
  callees with lazy frames, accessors and `apply`/`call` inlined).
- `xtask`'s `custom-alloc` feature (our allocator) is on by default, and the
  bench web view (`cargo xtask bench js`/`jsspeed`, the `__js`/`__jspage`
  children) refuses to run without it unless `RUSTOMIUM_BENCH_SYSTEM_ALLOC=1`:
  a plain release build of xtask had put the bench child on the Windows heap,
  and its profiles showed ~25 % of the renderer thread there (0 % with ours).
- Faster restyles: the style sharing cache and the interned match lists
  hash with a fast hasher instead of SipHash (a fifth of incremental restyle
  time on Speedometer's Complex-DOM suites), as do the DOM's shadow-root,
  slot and form-control side tables (`flat_tree_parent`, node frees); parsed
  `style` attributes are looked up without copying the text, and the caches
  of parsed `style` attributes and presentational hints are bounded (pages
  that animate through `style` grew them without limit).
- CSS transition and animation events (`transitionrun`/`start`/`end`,
  `animationstart`/`end`/…) are dispatched only when a listener or event
  handler can receive them; a transitioned list no longer runs one page
  task per element.
- Restyles after class changes of list items and SVG elements, and after
  animations start or stop, are proportional to what changed: those elements
  were assumed to reach their descendants through presentational hints
  whatever changed, so a class change restyled the element's subtree and
  every later sibling whole (completing 100 TodoMVC items restyled about 5000
  subtrees), and elements whose animations started were restyled as if
  their attributes had changed. Now only a change of the attributes that
  give hints (not `class`, `id`, `style`, `data-*`, `aria-*`) does, and
  animated elements are restyled alone. Adding 100 items on Speedometer's
  TodoMVC-React-Complex-DOM restyles 1590 elements instead of 7136.
- On D3D12 the window and WebGL compile their shaders with DXC, the DirectX
  Shader Compiler (v1.9.2609, `dxcompiler.dll` alone: its internal validator
  writes the validator hash, so `dxil.dll` is not needed), which the
  Windows packages now ship next to `rustomium.exe`: Vello's pipelines are
  ready in about 190 ms instead of 780 ms with FXC (`d3dcompiler_47.dll`),
  which matters since the GPU crash guard moves NVIDIA Vulkan crashes to
  D3D12. Without the DLL, or if DXC does not load, FXC is used as before;
  `WGPU_DX12_COMPILER=fxc`/`dxc` force one. Development builds get the DLL
  from `packaging/windows/fetch-dxc.ps1` (downloaded into `target/tools/`,
  SHA-256 checked, copied next to the executables).

### Fixed

- `<body onload>` (and the other body handlers that belong to the window)
  set in the HTML never ran.
- A request lost by a stale keep-alive connection is sent once more on a
  new connection (idempotent methods; any method on HTTP/2
  REFUSED_STREAM).
- Pages calling `getComputedStyle()` on many `display:none` elements (CNN)
  froze for seconds: unrendered elements now cost one side resolve per DOM
  version, not one per element.
- Typed-array reads in inlined functions no longer fall back to the
  interpreter (JetStream segmentation about 1.5× faster).
- Headless `--screenshot` runs answer camera/microphone requests instead
  of leaving `getUserMedia()` pending.
- Benchmarks and tests no longer change the GPU status of the user's
  browser: a start that crashed in the NVIDIA Vulkan driver during
  `cargo xtask bench` had made the GPU crash guard move every later start
  to the CPU. Browsers started by `cargo xtask` and by the integration
  tests keep their profile, logs and `gpu-status.txt` under `target/`
  (the new `RUSTOMIUM_DATA_DIR` replaces `%LOCALAPPDATA%\rustOmium`), and
  the tests that create wgpu devices run one at a time. The crash guard
  itself now moves Windows from Vulkan to D3D12 before the CPU, keeps a
  status per build, and confirms a start after 5 frames and 3 seconds.
- Pages that create and discard iframes no longer keep the discarded
  documents' script heaps: a frame whose scripts defined custom elements
  kept its whole realm (global object, prototypes, the frameworks' code and
  data) alive for the rest of the page's life through the definitions'
  registry, as did an element with `attachInternals()` (with its document)
  and a `fetch()`, `XMLHttpRequest` or event stream that was still open when
  the frame went away (until it was answered, if ever). Over a Speedometer
  3.1 run the live script heap grew 17-fold (39,000 to 683,000 cells, every
  later full collection tracing all of it); it now returns to 22,000 to
  31,000 cells between suites and never exceeds 100,000.
  A discarded window's `customElements` keeps answering with the same
  object.
- A frame's `load` events (its window's, then the frame element's) wait for
  the frame document's stylesheets and images, as in browsers; they fired
  right after its `DOMContentLoaded`, before any of them was requested.
- The limit of 512 images per document counts each frame document
  separately, and the images of discarded frame documents are released
  (decoded images stayed in memory for the page's life); CSS images count
  apart.

- **Frames stopped loading stylesheets after 64.** The limit of 64
  stylesheets per document counted the `<link>` sheets of every document a
  frame had shown, so once 64 had loaded, every later frame document
  rendered without its CSS. Speedometer, which loads each suite in a frame,
  ran from its third iteration on with unstyled suites: Editor-CodeMirror's
  editor was no longer height-limited, CodeMirror rendered all 29 870 lines
  of its document and each iteration took 13–16 s instead of ~0.2 s (the
  456× gap in the alpha.9 report), and the Complex-DOM suites looked faster
  than they are. Each frame document now has its own limit, and the
  stylesheets of discarded frame documents are released (they stayed in
  memory, and in the page's style engine, for the life of the page).
- `Range.getClientRects()`/`getBoundingClientRect()`, `caretPositionFromPoint()`
  and the selection's text in a frame were computed with the page's layout
  (empty rectangles, or a layout of the frame document in the page's
  viewport that replaced the page's own until the next change); they now
  use the frame's.
- Layout and style queries from a frame document's `load` listeners see
  the frame document (it was only known to the page's engine at the next
  rendering).
- **Faster JavaScript** (oxide-js; oxjs, milliseconds per iteration
  before → after, interleaved A/B runs): the baseline JIT now also compiles
  generators, async functions and code that uses `eval` or `with` (ARES-6
  ML 2460 → 1173, Basic 103 → 72); adding a property that shadows a
  prototype's default value and object literal properties hit inline
  caches (Octane raytrace 401 → 196); `Function.prototype.call`/`apply`
  called from JavaScript push the callee's frame directly; calls of
  built-ins, `instanceof` (earley-boyer 173 → 148), stores that fill or
  append array elements (stanford-crypto-aes 151 → 109, SunSpider
  access-nsieve 16 → 9), integer operands of any expression and loops with
  constant conditions (float-mm.c 1.2×, gaussian-blur 171 → 146) are
  cheaper. See `docs/perf-baseline.md` §9 for all subtests and the input
  for the optimizing-JIT decision (PC-P3).
- `rustomium-sampler` symbolizes short-lived processes (a run under about a
  second came out as 100% JIT code); `OXJS_JIT_DUMP=<function>` prints a
  function's bytecode, Cranelift IR and machine code, and
  `OXJS_INTERP_PROFILE=1` which code the interpreter runs.

- **Startup is back to alpha.6 speed**: every child process gets the OS media decoders
  (H.264, HEVC, AAC) on its command line, and the first renderer of every run waited
  about 100 ms for the browser to probe Media Foundation (which also loaded the
  framework and its worker threads into the browser process). The answer is now kept
  in `os-codecs.txt` of the local data directory, keyed by the build and the system's
  decoder libraries and trusted for a week, so later runs probe nothing: headless
  `--screenshot` reaches its first frame in about 70 ms again (was 163 ms), and the
  browser process of an empty session has 5 fewer threads and 1.6 MB less private memory.
- **`<video preload="none">` starts no media process** until it is played (or its
  `preload` changes): HTML's optional suspension now happens in the renderer, which
  creates no player for it, instead of in a player that then waits. Pages such as
  Wikipedia articles (a video thumbnail) save the process (about 22 MB working set).
- **Headless screenshots of animated pages**: frames that only advance animations
  repeating forever (Wikipedia's pulsating "new feature" dot, spinners) no longer keep
  `--screenshot` waiting for the page to go quiet until its 5 s limit; the renderer marks
  such frames (`FrameReady::endless_animation`). Wikipedia and GitHub screenshots take about
  0.55 s instead of 4–6 s (net of the 1.5 s quiet window).
- **MotionMark runs through**: `new frame.contentWindow.Image()` (images created from a
  frame's window and not inserted anywhere) never loaded, which stalled the Leaves test;
  `SVGTransform`, `SVGTransformList` and the `transform`, `gradientTransform` and
  `patternTransform` lists were missing (the Suits test); and `getComputedStyle()` refused elements of other windows (the frame queries above now
  also cover a frame's initial document).
- **`requestAnimationFrame` at 60 Hz on Windows** (was 32–34 Hz): the renderer's waits
  ended on the 15.6 ms system timer tick, so its 16 ms frame deadline became 31 ms. The
  renderer now asks for 1 ms timer resolution while frames, animations or short timers
  are due, and gives it back after 2 s without one.
- `RUSTOMIUM_TRACE` also records headless `--screenshot` runs (the trace is written
  before the renderers shut down).
- Script fetches that `requestAnimationFrame` callbacks start (module loaders) go out
  before that frame is painted, not after it.

## [0.1.0-alpha.9] - 2026-11-29

### Added

- **WebRTC data channels** (`docs/design-webrtc.md`, D-29): `RTCPeerConnection`
  (offers and answers, implicit `setLocalDescription`, trickle ICE, signaling/ICE/connection
  states, `negotiationneeded`, `getStats()`, `generateCertificate()`), `RTCDataChannel`
  (reliable and partially reliable, ordered or not, negotiated ids, text, binary and Blob
  messages, `bufferedAmount`), `RTCSessionDescription`, `RTCIceCandidate`,
  `RTCRtpSender/Receiver/Transceiver` with `getCapabilities()`, the transport and event
  interfaces. ICE, DTLS and SCTP run in the sandboxed network service (str0m); pages see
  host candidates only as random mDNS names, never a local IP address. Offers and codec
  capabilities are the same as Chrome's; data channels interoperate with Chrome. Media
  (remote audio/video, camera and microphone) comes later.
- **WebRTC remote audio and video** (WebRTC v2, `docs/design-webrtc.md`): remote tracks
  play in `<video>`/`<audio>` with `srcObject = stream` (autoplay with sound, as Chrome
  allows for MediaStreams), and in Web Audio through `createMediaStreamSource()`. Opus,
  G.711 (PCMU/PCMA), G.722, VP8, VP9, AV1 and H.264 (where the OS decodes it) are
  received; packet loss is repaired with NACK/RTX, decoders ask for key frames (PLI),
  receiver reports and transport-wide congestion control feedback are sent, a jitter
  buffer smooths audio and video is lip-synced to audio by the RTCP sender reports.
  Tracks unmute when media arrives and group into streams by their `msid`;
  `getStats()` reports `inbound-rtp`, `codec`, `remote-outbound-rtp` and `media-playout`
  like Chrome; `RTCRtpReceiver.getSynchronizationSources()` and `getParameters()` work.
  Decoding runs in the site's media process, which receives the frames from the network
  service directly; the renderer never handles media.
- **H.264, HEVC and AAC on Linux** (`docs/linux-parity.md`): as Firefox does, the
  distribution's FFmpeg (`libavcodec.so.58` to `.62`, FFmpeg 4 to 8) is loaded at run
  time in the sandboxed media process and decodes them in software, for `<video>`,
  `<audio>`, Media Source Extensions, `decodeAudioData()` and WebRTC's H.264 receive
  path. The AppImage ships no FFmpeg and does not link against it; without it (or with
  a build lacking these decoders, like Fedora's `ffmpeg-free`) `canPlayType()`,
  `MediaSource.isTypeSupported()` and `MediaCapabilities` report the codecs as
  unsupported, as before. `RUSTOMIUM_NO_FFMPEG=1` turns it off.
- **Linux native crash report**: a crash signal (SIGSEGV, SIGBUS, SIGILL, SIGFPE,
  SIGABRT) in the browser process writes the faulting address and module (e.g. a GPU
  driver) to the log, as on Windows.
- **Camera, microphone and two-way WebRTC calls** (WebRTC v3, `docs/design-webrtc.md` §13):
  `navigator.mediaDevices.getUserMedia()` (constraints with `exact`/`ideal`/`min`/`max`,
  `OverconstrainedError`, Chrome's messages), `enumerateDevices()` (per-origin device ids,
  labels only after permission), `getSupportedConstraints()`, `devicechange`, the legacy
  `webkitGetUserMedia`; local `MediaStreamTrack`s with `stop()`, `clone()`, `enabled`,
  `ended`, `getSettings()`, `getCapabilities()`, `getConstraints()`, `applyConstraints()`.
  The browser asks before a site may use the camera or microphone ("Allow while visiting
  the site", "Allow this time", "Never allow"), remembers the decision per site (Settings →
  Site settings resets it and ends a running capture), shows a camera or microphone in the
  tab while a page captures, and answers `navigator.permissions.query()`. Devices are opened
  by a new capture process (cameras through Media Foundation, microphones through WASAPI);
  frames reach the site's media process through shared memory, never the page. A camera
  previews in `<video srcObject>`; tracks added to an `RTCPeerConnection` are encoded there
  (Opus, VP8, VP9, H.264 through Media Foundation) and sent with RTX, key frames on PLI/FIR
  and the transport-wide bandwidth estimate setting the bitrate; `RTCRtpSender.replaceTrack()`
  and `setParameters()` (`active`, `maxBitrate`, `maxFramerate`, `scaleResolutionDownBy`)
  work, `getStats()` reports `outbound-rtp`, `media-source` and `remote-inbound-rtp`.
  After camera or microphone permission, a site's peer connections use real host
  addresses instead of mDNS names, as Chrome does. `--use-fake-device-for-media-stream` and
  `--use-fake-ui-for-media-stream[=deny]` (Chrome's switches) give synthetic devices and
  answer prompts automatically for tests. No echo cancellation of our own yet.

### Changed

- **Linux desktop integration**: started without a terminal (a desktop launcher, whose
  output goes to the session journal), the browser writes its log to
  `$XDG_STATE_HOME/rustomium/logs` as Windows does, and reports fatal errors with zenity
  or kdialog when installed; windows carry the `rustomium` Wayland app id / X11 class
  (the desktop entry's icon) and the window icon on X11; the clipboard also works on
  Wayland compositors with the data-control protocol (KDE, wlroots) without XWayland.

- **Incremental restyles on pages with shadow trees** (web components, GitHub, Lit):
  attaching a shadow root or assigning slots no longer resets the DOM change log (it
  caused full restyles and relayouts); class, ID and attribute changes are invalidated
  precisely inside and around shadow trees (`:host()`, `:host-context()`, `::slotted()`
  reach only the host, its subtree or the slotted element); a host is restyled whole only
  when slot assignment can change; shadow trees with the same stylesheets share their
  rule maps; focus changes restyle only what the focus pseudo-classes reach.
- **Cheaper style invalidation**: a class or attribute change evaluates only the `:has()`
  rules whose arguments read a feature that changed; the elements matching the rules of a
  new or changed stylesheet are found with the ancestor Bloom filter, as a full restyle
  matches; a stylesheet change rescans only the selectors of the sheets that changed (their
  features are kept per sheet); each incremental restyle no longer copies the selector
  feature tables. On cnn.com, style invalidation in the first 15 s takes about 0.47 s instead
  of 1.16 s.
- **Style sharing cache**: an element whose parent's subtree matched like a recently styled
  element's (siblings, and cousins whose parents shared) takes that element's matched rules
  when they have the same type, ID, classes, `style` attribute and presentational hints and
  match the same attribute, pseudo-class, sibling, `:has()` and `@container` rules; only
  those rules are matched for it. Exact: `--verify-style` and `RUSTOMIUM_VERIFY_STYLE=1`
  compare with resolves without sharing (full restyles too). On cnn.com a fifth of the
  restyled elements share, but matching per element is only a few percent cheaper (a third
  of its rules need revalidation); on ansa.it 40% share and 30% fewer rules are looked at.
  `RUSTOMIUM_NO_STYLE_SHARING=1` turns it off.
- **Cheaper stylesheet changes**: each stylesheet's rules are indexed once (per media and
  quirks mode) and a resolution's rule maps are merged from them, so inserting, removing or
  changing a `<style>` (CSSOM `insertRule` too) in the middle of the list indexes only that
  sheet; the list of stylesheets is updated from the DOM changes instead of walking the
  document. `:has()` invalidation for inserted and removed elements evaluates only the
  `:has()` rules their elements may match (positions, siblings and `:empty` still reach
  all). On cnn.com (first 15 s, six paired runs) style invalidation takes about 0.35 s
  instead of 0.49 s (`:has()` 0.21 → 0.12 s) and collecting rules 0.15 s instead of 0.21 s;
  on ansa.it invalidation takes 0.09 s instead of 0.14 s.

### Fixed

- **WebRTC data channels**: messages up to the remote's `max-message-size` (262144 against
  Chrome, was 64 KiB) and empty messages (`send('')`) are delivered.
- A GPU driver that crashes or hangs while the window's GPU device and shaders are being
  set up now counts against the GPU: after two such starts in a row the browser starts on
  the CPU by itself. Before, such a crash happened before the start was recorded, so the
  browser never started without `--disable-gpu`.
- A native crash of the browser process (for example inside a graphics driver) is now
  written to the log, with the exception, the faulting module and offset, and reported in
  a message box when there is no terminal. The process used to vanish without a trace.
- Incremental restyles: a position change of an element read by a compound nested in a
  sibling reference (`section:not(:last-child > .x) ~ p`) was missed; SVG removed from a
  `display: none` subtree left styles on elements a full restyle no longer styles.

## [0.1.0-alpha.8] - 2026-11-28

### Added

- **`navigator.userAgentData`** (User-Agent Client Hints): `brands`, `mobile`, `platform`,
  `getHighEntropyValues()` (architecture, bitness, form factors, full version list,
  platform version, ...) and `toJSON()`, derived from the user-agent string with
  Chrome's GREASE brand algorithm (`Chromium` 142, `rustOmium`, `Not_A Brand`; never
  `Google Chrome`). Requests to secure origins carry the matching `Sec-CH-UA`,
  `Sec-CH-UA-Mobile` and `Sec-CH-UA-Platform` headers, as Chrome sends them.
- **`navigator.connection`** (Network Information API): `effectiveType`, `rtt`,
  `downlink`, `saveData` and `onchange`, with the rounded values Chrome reports on a
  desktop (also in workers).
- **WebGL in `--headless` and `--screenshot` modes**: without a window, WebGL draws on
  a GPU device of its own (the software adapter, WARP on Windows, when there is no GPU),
  as Chrome falls back to SwiftShader. Screenshots also get storage (in memory) and
  media players (silent), like a browser tab.
- **Keyboard API** (`navigator.keyboard`): `getLayoutMap()` resolves a
  `KeyboardLayoutMap` of the user's keyboard layout (on Windows the active layout, or the
  first Latin one installed, read by the browser: renderers cannot ask the OS), with the
  48 writing-system keys Chrome reports for US QWERTY. Cross-origin frames get Chrome's
  `SecurityError` unless their frame allows `keyboard-map`; `lock()` resolves in
  top-level documents (with Chrome's `InvalidAccessError` for key codes that do not
  exist) and rejects in frames.
- **Battery Status API** (`navigator.getBattery()`): a `BatteryManager` with the OS power
  status (Windows `GetSystemPowerStatus`, mapped as Chrome does; a desktop without a
  battery reports charging, level 1) and its change events. Like `navigator.keyboard`,
  only in secure contexts. `navigator.gpu` stays absent: without WebGPU, Chrome's
  `requestAdapter()` resolving `null` would not change what sites can do.

- **Accessibility for screen readers** (Narrator, NVDA, JAWS through UI Automation on
  Windows; Orca through AT-SPI on Linux; VoiceOver through NSAccessibility on macOS, via
  AccessKit). The browser's controls are exposed with roles, names and states: the tab
  strip as a tab list (the selected tab, "Close tab" buttons), the toolbar's buttons
  (Back, Forward, Reload/Stop, Downloads, Profile, the app menu), the address bar as an
  editable combo box, the find bar, the app menu and its items with their shortcuts, the
  downloads and password bubbles and page prompts as dialogs. Web pages are exposed as
  well: headings with levels, links with their addresses, landmarks (banner, navigation,
  main, footer, regions, forms, search), lists, tables with rows, cells and headers,
  images with their alt text, form fields with labels, values and states (checked,
  expanded, required, invalid, disabled), sliders and progress bars, and the text of the
  page, following the HTML-AAM, WAI-ARIA 1.2 and accessible-name 1.2 rules (`role`,
  `aria-label`, `aria-labelledby`, `aria-describedby`, `aria-hidden`, ...). Live regions
  (`aria-live`, `role=alert`/`status`) are announced. A screen reader can move the focus,
  click, set field values, step sliders, scroll content into view and expand
  `<details>`; frames of other sites are part of the page's tree. Nothing of this costs
  anything until an assistive technology asks for it. Passes 87 % of the WPT `accname`
  tests, 90 % of `wai-aria` and 80 % of `html-aam` (computed roles and names).
- **Keyboard access to the whole window**: every button, the tabs and the menu items can
  be reached with Tab / Shift+Tab (tab strip, toolbar, find bar, then the page), F6 and
  Shift+F6 move between the address bar, the page and the tab strip (as in Chrome),
  Alt+Shift+T focuses the toolbar, arrow keys move between tabs (Enter selects, Delete
  closes) and menu items, a menu opened from the keyboard gets the focus and gives it
  back when closed, and keyboard focus is shown with a focus ring. Clicking a button
  with the mouse still leaves the focus on the page.
- **Web Audio** (milestone M5 of the media design): `AudioContext` (also as
  `webkitAudioContext`), `OfflineAudioContext`, `AudioBuffer`, `AudioParam` automation
  (set, linear and exponential ramps, targets, value curves, cancel and hold; a-rate and
  k-rate; audio-rate modulation), and every standard node: buffer, oscillator
  (band-limited, custom `PeriodicWave`) and constant sources, gain, delay (feedback
  loops), biquad and IIR filters with `getFrequencyResponse`, wave shaper (2x/4x
  oversampling), stereo and 3D panner with the listener, compressor, convolver (reverb),
  analyser (`getFloatFrequencyData` and friends, for visualizers), channel splitter and
  merger, the older `ScriptProcessorNode`, and `MediaElementAudioSourceNode`, which routes an `<audio>`/`<video>`
  element's sound through the graph. The graph renders on its own thread in the sandboxed
  renderer with our own engine (`rustomium-webaudio`) and plays through the tab's audio,
  so the tab's speaker icon and mute cover it, and it keeps playing in background tabs.
  `decodeAudioData` decodes in the sandboxed media process (MP3, AAC/M4A, Opus, Vorbis,
  FLAC, WAV). Like Chrome, a context created before any click on the page starts
  suspended and starts on `resume()` after one. Offline rendering is deterministic.
  Passes 92 % of the web-platform-tests for Web Audio. Not yet: `AudioWorklet`,
  MediaStream nodes, HRTF panning (equal-power is used), output
  device selection (`setSinkId`).
- **Partitioned cookies (CHIPS)** for third-party frames: an out-of-process iframe of
  another site than the page may store `Set-Cookie: ...; Secure; Partitioned` cookies
  (also through `document.cookie` and `cookieStore.set({..., partitioned: true})`);
  they are kept in a partition keyed by the page's top-level site and sent only under
  that site, as in Chrome. Its ordinary (unpartitioned) cookies stay blocked. A
  partitioned cookie a site sets as the top-level page lives in its own partition.
  Partitioned cookies are saved with the profile (the cookie database gains a
  partition column). `Secure` cookies now also work on `http://localhost` and other
  loopback hosts, as in Chrome and Firefox; `cookieStore.set` always adds `Secure` in
  secure contexts, as the Cookie Store API requires.
- **WebGL 1 and WebGL 2** (D-27, `docs/design-webgl.md`): `canvas.getContext('webgl')`,
  `'experimental-webgl'` and `'webgl2'` now return working contexts (they returned `null`).
  Shaders (GLSL ES 1.00 and 3.00) are translated to WGSL by our own compiler inside the
  sandboxed renderer, which also runs the whole GL state machine, so `getError`,
  `getParameter`, compile/link status and info logs never wait on another process. Draw
  calls go as self-contained command batches to a GL service in the browser that
  validates every handle, size and index range again and executes them on the GPU with
  wgpu (shaders through wgpu's validator with bounds checks and loop bounding); the
  canvas shows the result like a video frame, without repainting the page. Textures from
  arrays, `ImageData`, `<img>`, `<video>`, canvases and `ImageBitmap` (flip-Y and
  premultiply options), framebuffers, renderbuffers, MSAA, depth/stencil, instancing,
  vertex array objects, float and half-float textures, `readPixels`, `toDataURL` /
  `drawImage` of WebGL canvases, `WEBGL_lose_context` and the common extensions
  (`ANGLE_instanced_arrays`, `OES_vertex_array_object`, `OES_standard_derivatives`,
  `OES_element_index_uint`, `OES_texture_(half_)float(_linear)`, `WEBGL_depth_texture`,
  `EXT_texture_filter_anisotropic`, `EXT_color_buffer_float`, `WEBGL_debug_renderer_info`
  with a generic renderer string). get.webgl.org, webglreport.com and three.js examples
  render, and so do MapLibre GL maps (uniform buffer objects). Point sprites
  (`gl_PointSize`, `gl_PointCoord`) are emulated with quads. Not yet: transform feedback,
  queries, compressed textures, WebGL in workers (`OffscreenCanvas`), WebGL on the
  CPU rendering path. `cargo xtask webgl-cts` runs the Khronos conformance suite
  (`cargo xtask fetch webgl`) in process.
- **Out-of-process iframes** (site isolation for frames, D-26): a cross-site
  `<iframe>` now runs in its own sandboxed renderer process, locked to the frame's own
  site, instead of in the page's renderer. Its requests carry its own origin again, so
  same-origin XHR, `fetch()` and `same-origin` workers work in embedded frames
  (Google reCAPTCHA on any site, YouTube embeds), while it stays a third party of the
  page: its cookies stay blocked and its storage, HTTP cache entries, broadcast
  channels and shared workers are partitioned by the top-level site. The page paints a
  placeholder that the browser fills with the frame's picture, so clipping,
  transforms, opacity, sticky headers and page scrolling apply as before; the browser
  routes pointer, wheel (scrolling the frame, then the page at its end) and keyboard
  input to the frame under the pointer or with the focus, sizes the frame to its box,
  forwards its cursor and link status, and relays `postMessage` between processes
  (structured clone, `MessagePort`s included) with `parent`, `top`, `frames[i]`,
  `frames[name]`, `length` and `location` of remote windows working as for cross-origin
  frames. A crashed frame shows a sad frame in its box, not a sad tab; frame processes
  are listed in `rustomium://tasks` ("Subframe: site") and can be ended there. Same-site,
  `srcdoc`, `about:blank` and `data:` frames stay in the page's process. The number of
  frame processes follows the installed memory, as in Chrome: half of a renderer
  budget of (physical memory / 2) / 80 MiB, clamped to 4–82 renderers (16 GiB: 41
  frame processes, 8 GiB: 25, 4 GiB: 12); beyond it frames stay in-process as before
  (`RUSTOMIUM_MAX_FRAME_PROCESSES` overrides it). `RUSTOMIUM_OOPIF=0` turns the
  feature off. As in Chrome, a cross-site frame may navigate the top-level page only
  once the user has interacted with it (or with `sandbox="allow-top-navigation"`, or
  `allow-top-navigation-by-user-activation` right after a click or key press); blocked
  attempts log Chrome's "Unsafe attempt to initiate navigation" error to the console.
  `IntersectionObserver` in such a frame uses the tab's viewport as its implicit root
  (the browser tells the frame what of it shows), so a frame scrolled out of the page's
  view reports its targets as not intersecting; `rootBounds` is `null` there, as in
  Chrome. Not yet: frames as DevTools targets,
  Tab-key focus across processes, find in page inside frames, session history for frame
  navigations, permission prompts from frames (denied).
- **H.264 and AAC video and audio (Windows)**: most `.mp4` on the web now plays:
  `<video src=*.mp4>` and `<audio src=*.m4a>` with H.264 (Constrained Baseline, Main,
  High) and AAC (LC, HE-AAC v1/v2), and Media Source Extensions with fragmented MP4
  H.264/AAC (hls.js, dash.js and Shaka streams, separate or muxed source buffers,
  `changeType()` between AV1/VP9 and H.264). HEVC plays too where the HEVC Video
  Extensions are installed. The codecs are never bundled: Windows' own Media Foundation
  decoders run inside the sandboxed media process (no sandbox change), frames go the
  usual YUV path to the compositor (software decoding; hardware decoding comes later).
  `canPlayType()`, `MediaSource.isTypeSupported()` and `MediaCapabilities.decodingInfo()`
  report `avc1`/`avc3`/`hvc1`/`mp4a.40.*` from a probe the browser runs once at startup,
  so Windows N editions without the Media Feature Pack (and Linux and macOS, for now)
  honestly answer "no" and sites fall back to VP9/AV1 and Opus.
- **`position: sticky`**: sticky boxes now stick. A sticky box stays inside its
  nearest scroll container's scrollport (the viewport for the page; an `overflow`
  box's padding box less its padding), inset by `top`/`right`/`bottom`/`left`, and
  never leaves its containing block (the whole table for `thead th` and other table
  parts), so headers un-stick at the end of their section; both axes, nested sticky
  boxes and bottom-sticky footers work, and sticky boxes are stacking contexts as in
  Chrome. The offsets follow scrolling without relayout: the renderer moves the stuck
  boxes in the laid-out tree (scripts, `getBoundingClientRect()`, `offsetTop` and hit
  testing see them where they are drawn), and boxes stuck to the page carry their
  constraint in the display list, so the browser moves them in every frame while it
  scrolls the page, without waiting for the renderer.
- **WebSockets**: `new WebSocket(url, protocols)` in pages, dedicated and shared workers
  (`url`, `readyState`, `bufferedAmount`, `protocol`, `extensions`, `binaryType` `blob`/
  `arraybuffer`, `send()` of strings, `ArrayBuffer`s, views and `Blob`s in order,
  `close(code, reason)` with the spec's checks, `open`/`message`/`error`/`close` events,
  `CloseEvent`, `MessageEvent.origin`). Connections live in the sandboxed network
  service, never in the renderer: an RFC 6455 client over `ws:` and `wss:` (rustls, OS
  certificate store) with the `Origin` checked against the renderer's site lock, cookies
  only for the locked site (third-party cookies blocked, as for fetches), subprotocol
  negotiation, pings answered by the service, no extensions offered, Fetch's bad ports
  refused and `ws:` from `https:` pages refused (`SecurityError`, as in Chrome). Memory is
  bounded: messages up to 32 MB, the service stops reading a socket while 8 MB wait for
  the page, and more than 64 MB buffered for sending fails the connection. Navigating
  away, removing a frame or ending a worker closes its sockets. Remote debugging and the
  built-in developer tools' protocol hub get `Network.webSocketCreated`, handshake and
  frame events.
- **Site icons in the tabs.** A tab shows its page's icon instead of the globe: the
  best `<link rel=icon>` for a tab (a scalable one, else the size closest to 32 px; the
  last of equals, as Chrome), else `/favicon.ico` once the page is parsed, and the new
  icon when a script changes the link. The renderer fetches and decodes the icon (in its
  sandbox) and sends the browser at most 32×32 pixels; a page of the same site keeps the
  previous icon until its own arrives.
- **ICO, CUR and BMP images** (also in pages: `<img src=x.ico>`, CSS backgrounds):
  PNG and bitmap icon images, 1-, 4-, 8-, 16-, 24- and 32-bit bitmaps, palettes, bit
  fields and transparency masks; compressed (RLE) bitmaps are not decoded.
- **Developer tools (F12)**: F12, Ctrl+Shift+I or Ctrl+Shift+J (and "Developer tools"
  in the app menu) open our own developer tools for the active tab, in a window of their
  own next to the browser window (F12 again, in either window, closes them; they stay
  with their tab while it navigates or moves between windows and close with it). The
  tools are a page of our own engine, `rustomium://devtools`, with two panels.
  **Console**: `console.*` messages with their `file:line`, uncaught exceptions and
  unhandled rejections with their stack, the messages logged before the tools opened
  (the last 1000 of the page), repeated messages counted, `%s`/`%o` formats and groups;
  objects, arrays, functions and DOM nodes as previews that expand into their properties;
  an input line that evaluates in the page (Enter; Shift+Enter for a new line; Up/Down
  for history), clear (Ctrl+L), level and text filters, "Preserve log". **Network**: the
  tab's requests live (name, status, type, size, time, a waterfall), text and type
  filters (All, Fetch/XHR, Doc, CSS, JS, Font, Img, Media, Other), clear, "Preserve log",
  "Disable cache", and for the selected request its general, response and request
  headers, the response body fetched on demand (JSON pretty-printed, images previewed)
  and its timing. Long logs stay responsive: updates are batched, the request list only
  draws the rows in view, and the console keeps 2000 messages and the network log 3000
  requests (bodies: 10 MB per tab, 1 MB per response, as for remote debugging). The page
  talks to the DevTools protocol hub in-process (no listening socket without
  `--remote-debugging-port`) through a host bridge that only its own renderer gets, and
  may only use the console and network methods of the tab it was opened for.
  `--headless --auto-open-devtools-for-tabs` opens the tools as tabs (for tests).
- **IntersectionObserver and ResizeObserver on the real layout.** Both now follow their
  specs and run in the rendering steps: resize observations after style and layout,
  before paint (with the depth limit and the "ResizeObserver loop completed with
  undelivered notifications." error event), intersection observations after the frame's
  layout, and again when the page scrolls without a new frame. Intersections use the
  painted geometry (transforms included): the overflow clips of the target's
  containing blocks, the frames' viewports up to the top-level viewport for targets in
  iframes, explicit element or document roots, `rootMargin` (px, %, absolute units),
  `scrollMargin`, every threshold, `takeRecords()`, and `isIntersecting` /
  `intersectionRatio` / `rootBounds` as in Chrome (`display: none` targets do not
  intersect; `trackVisibility` is accepted and treated as visible). ResizeObserver
  reports `contentRect` and the content-box, border-box and device-pixel-content-box
  sizes; SVG elements without a CSS box use their bounding box. Pages without
  observers pay nothing; observers are kept alive by the elements they observe, so
  dropped observers of removed elements are collected. Lazy-loading libraries,
  infinite scroll, sticky headers and charts that follow their container's size now
  react as the page scrolls and changes.
- **`<img loading=lazy>`** loads once the image comes within 1250 px of the viewport
  (as Chrome on fast connections), checked after each frame and as the page scrolls;
  until then it is not requested.

### Changed

- **A class, ID or attribute change restyles what selectors read of it**, not the
  element's whole subtree (Blink-style invalidation sets): `.zone.on .ad` restyles the
  `.ad` elements inside the zone, `.a + .b` the next sibling, `:nth-child(2 of .x)` the
  siblings it counts, `[class^=card]` nothing when the class still starts with `card`;
  `:has()` compounds and `:first-child`-like positions reached through selectors work the
  same way. Elements that only inherit changed values are recomputed from the rules they
  matched before instead of matching their selectors again, a class on `<html>` no longer
  restyles the whole document, and the elements a stylesheet change matches are restyled
  without their subtrees. On cnn.com the 38 restyles that follow a single class change
  (its script reads `offsetTop` after marking each zone) restyle 180 elements in total
  instead of 32 800; elements restyled in the first 15 s: cnn.com 167 000 → 133 000,
  ansa.it 75 000 → 49 000 (full restyles 16 → 5), Wikipedia 57 000 → 46 000. Restyles that
  missed changes were fixed on the way (found by a randomized comparison with full
  restyles): `:has(~ x)` after removals, `:has()` inside subtrees built before being
  inserted, `:first-child` next to insertions, `* + x`, removals between `a + b`.
- **Insertions, removals and stylesheet changes restyle what selectors read of them**,
  not every later sibling or subtree: an element coming or going among its siblings
  restyles the siblings whose `.a ~ .b`-like references may match it and those behind the
  gap it opens in `+` chains; after children change only the siblings whose positions a
  selector reads are restyled (no longer every child, for the UA's `summary:first-of-type`
  rules); `:empty` and `X > *` references reach the siblings and children they name;
  changes inside nodes inserted in the same batch, and inside hidden SVG sprites, no
  longer restyle the document; a subject without features of its own is narrowed by its
  parent's (`.items > :not(:last-child)`); stylesheet changes that bring other attribute
  features keep the incremental path (class and ID tokens no longer depend on the rule
  maps). Elements whose parent only changed custom properties keep their values when
  nothing they match reads `var()`. First 15 s, elements restyled (same machine and load,
  counts are what to trust): cnn.com 133 600 → 32 900 (restyles over 1000 elements 34 → 11;
  the ~30 body-level restyles of ~3700 elements are gone; match and cascade 5.4 s → 2.1 s),
  repubblica.it 19 100 → 9 000, Wikipedia 46 200 → 21 900, ansa.it 42 300 → 28 000;
  GitHub unchanged (19 000).

- **Restyles touch less of the page** (cnn.com spent more than half of its first ten
  seconds restyling its 4000 elements). A transition or animation that starts or ends
  restyles its own element instead of the whole document; a stylesheet change that adds
  `@keyframes` (as styled-components does, one rule at a time) restyles the elements
  animated with them, a loaded `@import` the elements its rules match, an `@font-face`
  nothing, and sheets of up to 4096 changed rules stay incremental (they were limited to
  256); an element inserted where no `+` / `~` selector can match it no longer restyles
  all its later siblings with their subtrees (a script appended to `<head>` restyled the
  whole body on pages with `:empty` in a sibling selector); `:has()` compounds are only
  tried on the elements whose ID, classes or type they need. On cnn.com the first 15 s
  restyle in full 3 to 5 times instead of 17 to 18, restyling takes 4.5 s instead of
  6.7 s, tasks longer than 200 ms add up to 3 s instead of 7.5 s and the `load` event
  comes at 2.6 s instead of 3.3 s; on ansa.it restyling takes 1.2 s instead of 1.8 s.

### Fixed

- **Restyles that missed changes** (found by the randomized comparison with full
  restyles, WPT and `reftest --verify-style`): an element that no selector names inserted
  or removed inside a `+` chain (`.a + .c + .b`), `:has(~ :nth-of-type(2))` of later
  siblings after a removal, `:has()` arguments with `+` / `~` inside
  (`:has(.p + .c ~ .d .e)`), positions read by removed rules, and the children of a
  `display: contents` element whose parent stopped being a flex container (they stayed
  blockified). 112 more WPT `css/` subtests pass (100 in `css/selectors`).
- **Subresources and icon links of a DOM change that a frame rendered before discovery
  ran are loaded**: the renderer looked for new images, stylesheets and icon links only
  while a frame was pending, so a change rendered first was never searched (a page with
  `<link rel=icon>` sometimes got `/favicon.ico` instead).
- **`PermissionStatus` objects have no own properties** (they carried `_name` and
  `_state`, which scripts enumerating them saw and Chrome's do not have).
- **The `device-width`, `device-height` and `device-aspect-ratio` media features use the
  monitor** (in CSS px, as `screen.width`/`screen.height`), in stylesheets, `<link media>`,
  `<source media>` and `matchMedia()`, instead of the viewport (still the stand-in when
  the browser sends no screen information); moving the window to another monitor
  evaluates them again (styles and `matchMedia` `change` events).
- **The browser could hang forever when exiting** (seen with `--screenshot`, about 1 run
  in 100 on a busy machine, and in test runs): on Windows, `ExitProcess` ends the other
  threads wherever they are, and the exiting thread's allocator hook then waited for a lock
  one of them held. At process exit the allocator no longer takes its shared locks.
- **Seeking back in audio from a server without range support** works while the file is
  still downloading: it used to fail with a decode error ("stream can only be seeked
  forward") whenever the decoder had already read past the target; the bytes kept are
  read again, or the file is downloaded again from the start.
- **`screen`, `outerWidth`/`outerHeight` and `screenX`/`screenY` report the monitor and
  the browser window** (in CSS px of the monitor's scale; the work area without the
  taskbar for `availWidth`/`availHeight`/`availLeft`/`availTop`), the same in every
  frame, out-of-process frames included, and follow the window as it moves or resizes.
  They returned the viewport, and inside a frame the frame's size. `screen.orientation`
  follows the screen.
- **`Notification.permission` in out-of-process frames** is `denied` for frames of
  another origin than the page, as in Chrome (and as frames in the page's process
  already answered); top-level documents start at `default` / `prompt`.
- **Media elements without a media service fail with `MEDIA_ERR_SRC_NOT_SUPPORTED`**
  (code 4, as Chrome reports undecodable `data:` URLs) instead of a decode error; in
  `--screenshot` mode they never fired `error` at all.
- **`getContext('webgl')` no longer blocks a page for 5 seconds** when no GL service
  answers (headless loads): it returns `null` at once.
- **`CompressionStream('gzip')` writes zlib's header**: the operating system byte zlib
  and Chrome write, instead of "unknown".
- **Storage APIs in `--screenshot` mode**: `localStorage`, IndexedDB, the Cache API and
  `navigator.storage.estimate()` work there now (they failed with "The Cache API is not
  available in this context", which Kasada's fingerprinting frame hit). Cross-site
  frames keep their storage partitioned by the top-level site.

- **cnn.com no longer reports "IMA SDK is either not loaded from a google domain" or
  takes the browser for an ad blocker.** cnn inserts the IMA SDK's `<script>` and
  removes it again if it has not loaded within about a second; the renderer kept the
  request, and then the arrived script, waiting behind the page's run of timers (up to
  a second each), so the SDK ran after its element was gone. A run of page tasks now
  ends, between two tasks, once a task asked for a fetch or a script, frame document or
  `fetch()` / XHR response arrived; web font discovery (a layout) waits for a rendering
  opportunity instead of following every task.
- **Kasada bot protection (Twitch and many other sites) runs further.** Its scripts
  assign objects to `error.stack`, which threw "Error.prototype.stack must be a
  string": `stack` is now an own accessor of each error that keeps any value, as in
  Chrome, and exceptions thrown by the platform (`DOMException`) have a `stack` too.
  Platform functions written in JavaScript no longer reveal their source through
  `Function.prototype.toString` (they read `function query() { [native code] }`, as in
  Chrome) and their frames no longer appear in stack traces.
  `navigator.hardwareConcurrency` reports the logical processors (it was always 1),
  `navigator.mediaDevices` exists in secure contexts (it was missing everywhere),
  `innerWidth`/`innerHeight`/`outerWidth`/`outerHeight` are whole pixels at fractional
  zoom, `screen.isExtended` is `false`, and `FontFace` loads `local()` sources (an
  installed font loads, a missing one fails with `NetworkError`; every `local()` source
  failed with `SyntaxError`).
- **Twitch live channels and VODs play, with chat.** The Amazon IVS player starts its
  wasm worker from an object URL and fetches the wasm cross-origin from a CDN that
  allows only twitch.tv (`Vary: Origin`). Object URLs are `data:` URLs in this engine,
  and the worker fetched with the opaque origin of its URL (`Origin: null`), so the CORS
  check failed and nothing played. A worker started from an object URL now has its
  creator's origin, as from a `blob:` URL; one from any other `data:` URL gets a new
  opaque origin, as specified (it had the creator's). Workers are secure contexts when
  their owner is (a `data:` worker of an `https:` page had no `crypto.subtle` or
  `caches`), and the main prelude no longer stops halfway in worker realms ("prelude
  failed: Cannot read properties of undefined (reading 'get')"; `PerformanceObserver`
  and `performance.mark()` were missing in workers).
- **Stylesheet `<link>`s fire `load` and `error`.** Neither event ever fired, so
  webpack's CSS chunk loader timed out and every lazily loaded component with CSS
  failed ("ChunkLoadError: Loading css chunk ... failed"): on twitch.tv the chat column
  and the offline channel page stayed empty. `load` fires once the sheet and its
  imports are in, `error` when the sheet cannot be fetched.
- **`document.currentScript` in frames.** It was `null` for scripts running in a
  frame's document (written into or inserted into an `about:blank` frame); each
  document now sees its own executing script (ad verification scripts read
  `document.currentScript.src` there and threw).
- The speculative preload scanner decodes numeric character references in URLs
  (`?sdkName&#x3D;js` was fetched literally, a wasted request).
- **`position: fixed` boxes stay put while the page scrolls.** Fixed headers, footers,
  chat buttons, cookie banners and modal dialogs scrolled away with the content, and
  clicks on them missed once the page was scrolled: the browser scrolls the page by
  moving its picture, and nothing held fixed boxes in place. The renderer now moves
  fixed boxes to the scroll position in the laid-out tree (hit testing,
  `getBoundingClientRect()`, `elementFromPoint()` and IntersectionObserver see them
  where they are on screen; `offsetTop` stays viewport-relative), and the display list
  marks them so the browser keeps them in place in every frame while it scrolls, nested
  correctly with sticky boxes and in frames (fixed to the frame's viewport). Fixed boxes
  inside a transformed, filtered or `contain: paint` ancestor scroll with it, as
  specified, and fixed boxes no longer make the page longer. `background-attachment:
  fixed` backgrounds stay in place too (they were positioned against the top of the
  page).
- **reCAPTCHA image challenges work.** Clicking a tile closed the challenge: the
  bubble holds a full-viewport `position: fixed` click catcher and, later with the same
  `z-index`, the challenge iframe, and absolutely positioned boxes were painted and hit
  in the stacking context of their containing block (the viewport) instead of their
  parent's, so the catcher was on top. They now paint and hit in tree order in their
  parent's stacking context. Frame documents also load their own CSS images (the
  challenge's reload, audio and info buttons, the check mark and the logo were missing)
  and run their CSS transitions (selected tiles never shrank), and a cross-origin
  window exposes its child frames by name (`parent.frames[name]`, which the challenge
  uses to find the checkbox frame on sites other than google.com).
- **Script errors on cnn.com and Gedi sites (repubblica.it) that Chrome does not
  show.** `navigator.vendor` is `"Google Inc."` (it was empty, the Firefox value,
  under a Chrome user agent) and Chrome's `navigator.webkitTemporaryStorage` /
  `webkitPersistentStorage` quota API exists, so the incognito detection these sites
  bundle identifies the browser instead of failing ("detectIncognito cannot determine
  the browser", "Cannot read properties of undefined (reading 'queryUsageAndQuota')");
  a profile on disk reports a 10 GiB quota per origin, as Chrome does, so it no longer
  reads as a private window. Cross-origin scripts answered with an HTML or JSON
  document (an error page) are blocked as Chrome's opaque response blocking does,
  firing the script's `error` event, instead of running as JavaScript ("SyntaxError:
  unexpected '<'"); scripts and style sheets with `X-Content-Type-Options: nosniff`
  and the wrong MIME type are blocked too. SVG text measures itself
  (`getComputedTextLength()` and the other `SVGTextContentElement` methods): cnn.com's
  charts failed with "not a function". Members of the interfaces written in JavaScript
  (`MessageEvent`, `URLSearchParams`, `Headers`, …) are enumerable, as WebIDL requires:
  repubblica.it's login library copies message events with `for…in` and dropped every
  reply of its SSO frame ("SSO Communication Timeout"). And "is not a function" errors
  name the callee as Chrome does (`window.turner_getGuid is not a function`).
- **`getBoundingClientRect()` and `getClientRects()` include CSS transforms**
  (`offsetWidth` and the other layout sizes do not, as in browsers).

- **Pages load in parallel again with a filled disk cache.** Every write to the HTTP
  cache (`<profile>/Cache/http_cache.sqlite`) summed the stored sizes with a table
  scan, and `size` sits after the body blob, so SQLite walked every body's overflow
  pages: over 100 ms per write with a 240 MB cache. Lookups share that connection, so
  each request of the page waited behind the writes of the previous ones (often until
  the 3 s lookup timeout), and pages came in a few requests at a time: repubblica.it
  had 143 of 245 images after 30 s (all 247 after 2.5 s now), corriere.it 79 of 256
  (285 of 286 after 11 s), cnn.com all images after 26 s (9.6 s). A covering index
  (`entries_lru`, added by a migration) now answers the sizes and the eviction order;
  traces show the lookups as `CacheLookup` spans.
- **Stalled image downloads no longer hold up the page's other images.** At most 8
  image downloads run at once, and each kept its turn until it finished, so 8 images
  from a server that never answers (ad servers) stopped every other image of the page
  until they timed out a minute later. A download now gives its turn to the next image
  after 1.5 s and goes on alongside.
- **Hovering links on busy pages reacts at once** (the pointer and the `:hover`
  underline took up to a second or more on news sites such as cnn.com while they
  load). User input now ends the renderer's run of page tasks between two tasks
  (it ran up to 1 s of timers and scripts before looking at input again), the frame
  showing a `:hover` / `:active` change goes out before the page's next tasks and
  without waiting for the frame interval a slow frame set (up to 300 ms while the
  page parses), and a hover change restyles only what it can affect: the elements
  whose state changed, the subtrees `.menu:hover .item` reads, and the ancestors
  `:has(a:hover)` reads (through the incremental restyle), in shadow trees and frames
  too, instead of the whole document and every frame document. A full restyle is
  left for selectors that read the hover state of an earlier sibling
  (`li:hover + li`). On cnn.com the frame with the underline went from about 250 ms
  after the pointer move (over 1 s at times while the page loads) to about 20 ms, on
  ansa.it from about 170 ms to 40–90 ms.
- **The renderer no longer crashes when the element under the pointer is removed.**
  When a page removed the hovered element and its node was freed, the next pointer
  move asked whether that element was a `<video controls>` and the tab's renderer
  stopped ("stale or foreign NodeId"). Lists that rebuild their rows under the pointer
  hit it (the developer tools' request list did).

## [0.1.0-alpha.6] - 2026-11-27

### Added

- **Our own memory allocator** (`rustomium-alloc`, `crates/alloc`) is the global
  allocator of `rustomium` (every process) and `oxjs` in place of the system heap: the
  Cargo feature `custom-alloc`, on by default there and opt-in for `xtask`; build with
  `--no-default-features` to go back to the system allocator. Thread-local heaps with 76 size classes up to
  512 KiB in pages of 4 MiB OS segments, lock-free frees from other threads, memory
  committed in 4 KiB steps as needed and handed back to the OS when pages and large
  blocks are free (and by `rustomium_alloc::trim()`, which the renderer calls after its
  memory trim), in-place `realloc`; `RUSTOMIUM_ALLOC_STATS=<ms>` prints its statistics;
  the `checks` feature is a debug mode that catches double frees, overflows and writes
  after free.
- **V8's mjsunit tests** as a conformance suite for oxide-js: `cargo xtask fetch v8`
  (sparse, partial clone of V8 at a pinned commit; BSD-3-Clause) and `cargo xtask mjsunit`
  (`--no-jit`, `--jit --jit-threshold 0`), with d8 shell shims, `%Native` calls rewritten to
  no-ops where they only steer V8's compilers, `mjsunit.status` honoured, crash isolation in
  worker processes and expectations in `tests/expectations/mjsunit.txt`. Also run in CI's
  conformance job.
- **Chrome DevTools Protocol** (remote debugging). `--remote-debugging-port=<port>`
  serves the protocol on 127.0.0.1 (with Chrome's `/json/*` endpoints and
  its Host, Origin and `PUT` checks; `--remote-allow-origins`,
  `--remote-debugging-address` for loopback addresses), so Chrome's DevTools
  can debug rustOmium's pages: the Console (console messages with
  expandable objects, uncaught errors and unhandled rejections, evaluation),
  the Network panel (requests with their real headers, status, remote
  address and response bodies, as the network service saw them; disable
  cache and extra headers), Elements (the document tree, box model and
  computed styles, read-only) and a screencast of the page. Targets,
  sessions, navigation, lifecycle events and screenshots work for
  automation clients too; `--headless --remote-debugging-port=<port>` runs
  without windows. See README, "Debugging pages with Chrome DevTools".
  `Page.stopLoading` stops the tab's load.
- Performance traces name what forced each restyle and layout outside a
  frame (`forced_by`: `offsetWidth`, `getBoundingClientRect`,
  `getComputedStyle: display`, …) and which `:has()` selectors cost what
  (`:has() work`, and the most expensive compounds of `:has()`
  invalidation). Test automation (`cargo xtask browse` style harnesses)
  gains `open <url>` and `stop-load`.
- **Compression Streams.** `CompressionStream` and `DecompressionStream`
  (`"gzip"`, `"deflate"`, `"deflate-raw"`) in windows and workers.
  Decompression streams: output comes in pieces of at most 64 KiB and is
  only produced as the page reads it, so a small "decompression bomb" never
  inflates in memory at once. Corrupt, truncated or trailing data errors
  the stream with a `TypeError`. ansa.it's ad configuration failed with
  "DecompressionStream is not defined".
- `new Response(body)` and `new Request(url, { body })` accept a `Blob` or
  a `ReadableStream` body (read when the body is consumed;
  `Response.clone()` tees a stream body), so
  `new Response(stream.pipeThrough(new DecompressionStream('gzip'))).json()`
  works.
- `cargo xtask bench js` runs Speedometer 3.1 and JetStream 2.2 to the end
  and reports per-subtest scores and the ratio to Chrome;
  `rustomium-sampler` (`tools/sampler`) is a sampling CPU profiler for
  Windows that needs no administrator rights (follows JIT frames).
- `cargo xtask wpt` runs testharness tests against the real style and
  layout engine (the renderer's, through the new
  `rustomium_renderer::LayoutHost`) in an 800×600 viewport with Ahem
  installed: `getComputedStyle()`, `offset*`, `getBoundingClientRect()`,
  `elementFromPoint()` and scrolling now answer from a layout, with the
  page's `<link>` sheets, `@import`s, `@font-face` fonts, images and frame
  documents loaded. CSS animations, transitions and `element.animate()`
  run on the page's virtual clock, with animation events and
  `requestAnimationFrame` callbacks every 16 ms; `test_driver.click()`
  fails at once instead of waiting for a person. Before, every computed
  value read `""` and all geometry was zero.
- `@supports` and `CSS.supports()` know `font-format()`, `font-tech()`
  and `at-rule()`.
- **Task manager.** Shift+Esc (or "Task manager" in the app menu) opens
  `rustomium://tasks`, or shows it if it is open: one row per process
  (the browser, which also composites and drives the GPU, the network
  service, each renderer with the tabs, sites and frame origins it hosts,
  and each media process with its renderer's tabs) with CPU % (100 = one
  core), private memory and working set, network bytes per second and in
  total, the script heap and the frame rate. The table updates every
  second while the page is open (nothing is sampled otherwise), sorts by
  any column, shows a row's tab on double-click, and offers "End process"
  for renderers and media processes (the tab shows its crash page).
  `rustomium --task-snapshot <ms> [url]` prints the same table after
  `<ms>` and exits, and `cargo xtask browse` reports every process's peak
  CPU and memory.
- **Audio.** `<audio>` and `new Audio()` play MP3, FLAC, Ogg Vorbis,
  Ogg Opus, WAV and audio-only WebM (Opus or Vorbis); `canPlayType()`
  answers honestly for exactly these (AAC is not supported). The full `HTMLMediaElement` API: `<source>` fallback,
  `play()` / `pause()` promises, the standard events, `currentTime`
  and seeking, `loop` (gapless), `volume` / `muted`, `playbackRate`
  (time-stretched, keeping the pitch; `preservesPitch = false` resamples),
  `preload`, `autoplay`, `buffered` /
  `seekable` / `played`, `MediaError`. Files stream with Range requests
  and download only as far ahead as useful. Decoding runs in a sandboxed
  media process per site (MP3, FLAC, Vorbis by symphonia, Opus by
  libopus); audio keeps playing in background tabs. `<audio controls>`
  shows a control bar (play/pause, time, seek bar, mute) usable with the
  mouse and keyboard.
- **Video.** `<video>` plays WebM (VP8, VP9, AV1) and MP4 (AV1, VP9)
  with Opus or Vorbis audio, decoded in the sandboxed media process
  (libvpx 1.17 and rav1d, bundled); H.264, HEVC and AAC are not
  supported and `canPlayType()` says so. Frames go straight to the
  browser's compositor (converted to RGB on the GPU) and stay in sync
  with the audio; late frames are dropped and reported by
  `getVideoPlaybackQuality()`. `videoWidth` / `videoHeight`, `resize`,
  `poster`, `object-fit` / `object-position`, muted autoplay, seeking
  with a frame shown while paused; video decoding pauses in background
  tabs while the audio keeps playing.
- **Video controls.** `<video controls>` overlays a control bar (play/
  pause, time, seek bar, mute, full screen) that shows on hover, focus
  or while paused; click the video to play or pause, `f` for full
  screen.
- **Captions.** `<track kind=subtitles|captions>` with WebVTT files:
  `textTracks`, `TextTrack` (`mode`, `cues`, `activeCues`, `cuechange`),
  `VTTCue`, `addTextTrack()`; showing cues are drawn centred at the
  bottom of the video (cue positioning and regions are not applied yet).
- **Media Source Extensions.** `MediaSource`, `SourceBuffer` and
  `SourceBufferList` (`appendBuffer`, `remove`, `abort`, `changeType`,
  `segments` and `sequence` modes, `timestampOffset`, append windows,
  `endOfStream`, live seekable ranges), attached with
  `URL.createObjectURL(mediaSource)` or `srcObject`. WebM and fragmented
  MP4 streams with VP8/VP9/AV1 and Opus/Vorbis; appended bytes are parsed
  only in the sandboxed media process, buffers are capped (150 MB video,
  12 MB audio, with eviction and `QuotaExceededError`), and seeking into
  media not appended yet waits for it. `MediaSource.isTypeSupported()`
  answers honestly (no H.264, HEVC or AAC), so streaming sites pick
  VP9/AV1 and Opus. YouTube's watch page plays (VP9 and Opus), including
  starting at a time; it currently stops after about 45 seconds.
- **Media Capabilities.** `navigator.mediaCapabilities.decodingInfo()`
  reports what plays and what software decoding keeps up with (smooth up
  to 1080p; never power-efficient); `encodingInfo()` reports no encoders.
- **User activation.** `navigator.userActivation` (`isActive`,
  `hasBeenActive`) and `navigator.getAutoplayPolicy()`.
- **Video on canvas.** `drawImage(video)`, `createPattern(video)` and
  `createImageBitmap(video)` draw the current frame; cross-origin video
  without CORS taints the canvas.
- **Autoplay policy.** Media may play with sound only after a click or
  key press on the page; muted media always may. Otherwise `play()`
  rejects with `NotAllowedError`. Site settings (`rustomium://settings`)
  can allow sound for a site.
- **Tab audio indicator.** A speaker in the tab shows which tab is
  playing sound; clicking it mutes or unmutes the tab.
- **File upload.** `<input type=file>` (with `multiple`, `accept` as the
  dialog's filter, and `webkitdirectory` for a whole folder) opens the
  system's file chooser, in the browser process: the sandboxed renderer
  never opens files, it gets the contents of the files the user picked,
  for that request only (one chooser per tab, only right after a click
  or key press in the page; at most 1000 files and 30 MB per choice).
  `input.files` (`FileList` of `File`s), `input.value`
  (`C:\fakepath\…`), `showPicker()`, `input` / `change` / `cancel`
  events, required-file validation, form submission as
  `multipart/form-data` with the files, `FormData` with `File` and `Blob`
  values (also from a form, and as `fetch()` / XHR bodies). Files dragged
  from the system onto a file input select them. On Linux the chooser is
  the XDG desktop portal; `RUSTOMIUM_FILE_CHOOSER=<paths>` (or `cancel`)
  answers it without a dialog (tests, automation).
- **HTTP authentication.** A `401` with `WWW-Authenticate: Basic` or
  `Digest` (MD5, SHA-256, `qop=auth`) on a page shows a sign-in prompt
  under the omnibox (with a warning on `http:`); the credentials stay in
  the network service for the session, per origin and realm, and are
  sent to that origin only (first-party requests), so the page and its
  subresources load. Subresource `401`s never prompt. Clearing cookies
  clears them; a saved password manager username for the origin is
  filled in.
- **Permissions and notifications.** `navigator.permissions.query()`
  answers from a per-origin permission store in the profile's
  Preferences; `Notification.permission` / `requestPermission()` ask
  with an Allow / Block prompt (only right after a user gesture, only in
  secure contexts and the top-level document), and notifications of
  allowed sites show as in-browser toasts. Site settings
  (`rustomium://settings`) list the decisions with a Reset per site.
  Unimplemented features are denied without errors: geolocation calls
  back with `PERMISSION_DENIED`, `getUserMedia()` rejects with
  `NotAllowedError`.
- **Pop-up blocker.** `window.open()` and script-activated
  `target=_blank` links or forms without user activation are blocked; a
  toolbar indicator lists what the page tried to open, with "Always allow"
  for the site (pop-ups of allowed sites open without a gesture).
- **Fullscreen.** `element.requestFullscreen()` (needs a user gesture),
  `document.exitFullscreen()`, `document.fullscreenElement` /
  `fullscreenEnabled`, `fullscreenchange` / `fullscreenerror` (also the
  `webkit` aliases), `:fullscreen`. The window goes borderless fullscreen
  and hides the tab strip and toolbar; Escape leaves, a tab switch or
  navigation too. F11 toggles fullscreen for the browser itself.
- **Print to PDF.** Ctrl+P, the menu's "Print to PDF…" and
  `window.print()` (after a user gesture; `beforeprint` / `afterprint`
  fire) save the page as an A4 PDF: the page is loaded again in a
  renderer styled for print (`@media print`), cut into pages and saved
  where the user chooses (`RUSTOMIUM_PRINT_TO=<file>` skips the dialog).
  Pages are images (no selectable text), and what scripts changed after
  loading is not printed.
- WPT: `fullscreen`, `permissions` and `notifications` added to
  `cargo xtask wpt` (43.7 %, 53.2 % and 7.5 %: most of their tests need
  `test_driver` user activation or permission control);
  `html/semantics/forms` gains the file input tests.
- The automation channel (`cargo xtask browse`) answers prompts:
  `prompt`, `answer <n>|close`, `field <n> <text>`, and `state` reports
  `fullscreen` and `popups_blocked`.
- **Scrollable boxes.** Elements with `overflow: auto`, `scroll` or
  `hidden` scroll their contents: the mouse wheel scrolls the innermost
  one under the pointer that can move that way (it gets a `scroll` event),
  and the page once it cannot move further (boxes that overflow by less
  than 32 px leave the wheel to the page); `scrollTop` / `scrollLeft`,
  `scrollTo()`, `scrollBy()` and `scrollIntoView()` work on them.
  Painting, clicks and `getBoundingClientRect()` follow the scrolled
  contents. Dialogs taller than the window with a scrolling body (YouTube's
  cookie consent) can now be scrolled to their buttons.
- `RUSTOMIUM_INPUT_LOG=1`: renderers print each input event dispatched to
  the page (time, type, target and its ancestors, canceled or not).
- `RUSTOMIUM_MEM_STATS=1`: renderers print an estimated memory breakdown
  (script heap by object kind, cell table, code, syntax trees, shapes,
  strings, DOM, decoded images) when a page completes and at shutdown.
  `cargo xtask bench memory` records it per renderer, reports private
  memory, and takes `--page <id>` (heavy corpus pages such as `ansa`).
- `RUSTOMIUM_VERIFY_STYLE=1` / `RUSTOMIUM_VERIFY_LAYOUT=1`: a checker for
  invalidation bugs. Every incremental restyle, and paints that did not
  restyle, are compared with a full restyle computed on the side; kept and
  incremental layouts with a full layout. Each mismatch is logged once as a
  `rustomium-verify:` line naming the element (path, id, classes), the
  pseudo-element, the differing properties (incremental vs full value) and
  what changed before it (DOM mutations with old and new attribute values,
  marked by their relation to the element; `:hover` / `:focus` changes;
  style invalidations; animations), with totals at shutdown. Off by default
  at no cost. `cargo xtask browse --verify` lists the mismatches in its
  report; `cargo xtask reftest --verify-style` (reftests made dynamic:
  elements removed and re-inserted, classes, ids, siblings and text toggled)
  and `cargo xtask wpt --verify-style` (after each event loop round) list
  the tests with mismatches.
- **Performance traces.** Every process (browser, renderers, network
  service, media processes) records spans into per-thread ring buffers,
  collected by the browser over IPC into one Chrome Trace Event file for
  <https://ui.perfetto.dev> or `chrome://tracing`, with real process and
  thread ids and names and the renderers' URLs: script tasks (with the
  script URL; timers with their function), microtasks, animation frame
  callbacks, HTML parsing, restyles (incremental or not and why; rule
  collection, invalidation, matching and cascade with element counts),
  layout (boxes laid out and reused, why a kept layout was dropped),
  paint, IPC messages and frames, scene encoding, raster and present,
  network requests, input, garbage collections, compilations and video
  decoding. Record from startup to exit with `RUSTOMIUM_TRACE=file.json`,
  from `rustomium://tracing` (Start, Stop and save), with Ctrl+Shift+Alt+T,
  or with the automation commands `trace start` / `trace stop <file>`.
  Off, a trace point costs one relaxed atomic load. The older
  `RUSTOMIUM_TRACE_*` diagnostics keep working (listed in the README).

### Changed

- **Fewer allocations in common built-ins** (oxide-js). String methods no
  longer format their possible TypeError text on every call; mapped
  `arguments` objects and the argument lists of `apply`, `call` and
  `Reflect.apply` reuse recycled storage (and `apply` with `arguments`
  copies it directly); typed-array accesses by name no longer convert the
  key to a number and back; spread and other native iteration over arrays
  skip the iterator result objects, and iterator states are recycled. In
  oxjs (allocations; median time per iteration, interleaved): cdjs 7.3M →
  2.5M, 498 → 443 ms; raytrace 5.0M → 0.13M, 451 → 411 ms; gbemu 19.4M →
  0.44M, 490 → 385 ms; Air 4.0M → 1.0M, 111 → 84 ms; UniPoker 3.5M →
  2.2M, 135 → 129 ms.
- **Allocation-heavy JavaScript is faster: cheaper garbage collection**
  (oxide-js). Most objects die young, and sweeping them cost a cache miss
  or two each because the nursery (cells allocated between minor
  collections) was as large as the live heap and at least 64 Ki cells.
  It now adapts between 8 Ki and 256 Ki cells: small enough to stay in
  the processor's caches, larger when minor collections have many roots
  (including the DOM nodes they trace) or many survivors. Dead objects'
  property, element and binding buffers are recycled for new objects
  instead of going back to the system allocator, and mapped `arguments`
  objects share their parameter map with the code. In oxjs (median time
  per iteration, interleaved runs): raytrace 560 → 431 ms, Air 135 →
  107 ms, SunSpider binary-trees 14 → 9 ms, Basic, UniPoker, pdfjs,
  splay, delta-blue 3–7% faster, cdjs and hash-map 1–2% slower
  (within noise); a loop allocating 3M five-property objects 1.7×
  faster.
  Programs whose objects outlive a small nursery only briefly get a
  larger one once full collections find most promoted objects dead (cdjs:
  half as many collections), and full collections free dead objects in
  batches so that their cache misses overlap (splay: full-collection
  sweeps about 10% shorter).
- Cheaper forced layouts for scripts that read geometry after each DOM
  change (`getBoundingClientRect()` after every click, as in Speedometer's
  NewsSite suites): the first query of a layout walks the fragment tree
  for its element instead of indexing every node, initial computed values
  are built once instead of per element, and building and matching box
  trees allocates less.
- Focus changes and stylesheet loads restyle incrementally: a focus
  change restyles the elements that lost and gained the focus (and their
  ancestors with `:focus-within`) unless a selector reads the focus of
  another element; a loaded `<link>` stylesheet restyles what its rules
  match (frame documents too). Both restyled the whole document. The box
  tree builder no longer allocates a vector per element.
- Less work per restyle and per collection: incremental restyles copy
  only the chunks of the style tables they change (the tables were copied
  whole), frame documents are no longer restyled from scratch when only
  the parent's images or frame list change, garbage collections find
  wrapped DOM nodes and record marks in bitsets instead of visiting every
  node slot, and text boxes are built without copying the text twice.
- **Faster JavaScript in the baseline JIT** (oxide-js): calls between
  compiled functions and their returns stay in machine code (the frame is
  pushed and popped by the compiled code from a per-call-site template
  instead of by the VM), and the common inline-cache cases run in machine
  code instead of helpers: method loads from prototypes, global and
  closure variables, dense array elements and typed array elements. In
  oxjs, compared with the previous JIT: a JavaScript call costs about half
  as much (51 → 26 ns), Octane richards 1.2×, delta-blue, navier-stokes
  and mandreel about 1.3×, float-mm and octane-zlib 1.3–1.4× and
  gaussian-blur 1.7× faster.
- **Faster regular expressions and code loading** (oxide-js): a regular
  expression scan skips start positions where no match can begin (from the
  characters the first few positions of a match can hold), and functions
  defined at the top level of a script or `eval` are only scope-analysed
  when first called. In oxjs: SunSpider regex-dna 3.5×, Octane regexp and
  coffeescript-wtb 1.35×, JetStream's first- and multi-inspector-code-load
  1.4× faster.
- The baseline JIT compiles very large functions without Cranelift's
  optimization passes, cutting background compile time (Octane regexp:
  7% less CPU in total); `OXJS_JIT_STATS=1` reports what the JIT compiled.
  Large functions must also run proportionally more often before they are
  compiled: on ansa.it the JIT compiles 40% less (1.1 s instead of 1.9–2.4 s
  of background CPU, 5.4 instead of 8.5 MB of machine code) and the page
  loads slightly faster.
- The baseline JIT uses what the interpreter saw: call sites that only
  called built-in functions and element accesses that never met a typed
  array get no inline code for those cases, a quarter less machine code
  and compile time on ansa.it, with the same speed.
- **Scripts that create many errors or slice long strings are much
  faster** (oxide-js): `Error.captureStackTrace` no longer formats the
  stack text until something reads it (the JetStream chai test: one
  iteration 10.1 s → 0.54 s in oxjs), and long `slice` / `substring` /
  `substr` / `trim` / `split` / RegExp-capture results share the
  original string's buffer instead of copying it, so tokenizers that
  repeatedly cut the rest of their input are linear (OfflineAssembler:
  10.7 s → 3.7 s for 5 iterations).
- On Windows the window has a drop shadow while it is not maximized (as
  Chrome), so its edge no longer blends into what is behind it.
- **Restyles after DOM changes do less work.** Scripts that alternate DOM
  writes and layout reads (CNN forces ~95 restyles while loading) paid a
  large restyle each time:
  - an element whose own attributes changed is restyled alone when no
    selector reads those attributes from its descendants or later
    siblings (`.open .item` does; a `style` attribute or a class only
    used for the element itself does not), and its descendants only
    where its values changed;
  - a class change no longer restyles the element's siblings unless
    sibling combinators read it, and an insertion or removal restyles
    the siblings alone (with their subtrees only where `:first-child`,
    `:nth-child()` and the like are read from an ancestor);
  - `insertRule()` and new or changed `<style>` sheets restyle only the
    elements their changed rules match instead of the whole document,
    and such edits, form control state changes and `adoptedStyleSheets`
    no longer throw away the DOM change log (each of these forced a
    whole-document restyle);
  - the stylesheet list is not collected again while no `<style>` or
    `<link>` changed, and the ancestor filter rejects rules without
    touching them;
  - a removal restyles only the siblings whose positions selectors read.
  On cnn.com (load with consent rejected) the elements styled during load
  drop from ~185,000 to ~160,000 and the full restyles over 5 ms from
  ~15 to ~9; the change log is no longer thrown away (~200 times per
  load before).
- **Faster restyles on script-heavy pages.** On the YouTube watch page
  most restyles fell back to restyling the whole document; now 93 % are
  incremental (was 54 %) and style time over a load with some hovering
  and clicking fell from 11.7 to 4.6 s, the longest restyle from 256 to
  33 ms. What changed:
  - Upgrading a custom element is logged as a change of that element
    (it changes what `:defined` matches) instead of erasing the DOM
    change log, which forced the next restyle to start over.
  - A full change log forgets only its older half.
  - A changed element whose nearer ancestors have no styles because an
    ancestor is `display: none` no longer forces a full restyle.
  - `:has()` invalidation checks compounds that only look a few levels
    down (`:has(> .x)`) only near the change, walks each ancestor once,
    and matches complex relative selectors (`:has(> .a [role=dialog])`)
    only where the compound next to the anchor can match.
- **No repaints for invisible animations.** An animation of an element
  without a box (such as one with `display: contents`) no longer
  repaints the page every frame (341 frames in 10 s, now 2).
- **Less memory per tab.** Four idle tabs (ansa.it, a Wikipedia article,
  github.com/rust-lang/rust, a DuckDuckGo results page) in a real window:
  1428 MB of private memory over the browser and its renderers (was
  2294 MB); the ansa.it renderer 654 MB (was 980 MB), the browser process
  41 MB (was 152 MB). What changed:
  - Script engine: the syntax trees kept for lazily compiled functions
    (about 180 MB on ansa.it, 320 MB on a CNBC article) are released once
    a page has loaded and parsed again from the source if one of their
    functions is first called later; hidden classes share one property
    list along a transition chain instead of copying it for every added
    property (84 MB → 13 MB of shapes on ansa.it); heap cells are 20%
    smaller (rare data moved out of line) and the cell table grows by a
    quarter instead of doubling.
  - A page that finished loading gets a full garbage collection and gives
    back rebuildable memory 10 s later, then every 30 s while it compiles
    new code; a page hidden for 30 s does it again.
  - Background tabs: after 30 s hidden, the browser keeps a tab's last
    picture without its images (decoded pixels released in the browser
    process); they are sent again when the tab is shown.

### Fixed

- **Pages with many large images stopped updating after their first
  frame** (repubblica.it, cnn.com): images, icons, logos and later style
  changes never appeared, cookie banners stayed invisible though they took
  the clicks, and screenshots (`--screenshot`, DevTools) showed whatever the
  first frame held, so results changed from run to run. A frame carries
  every image the renderer process has not sent the browser yet; once
  dozens of decoded photos arrived at once (1280x720 is 3.5 MiB each), the
  frame was larger than the 64 MiB IPC message limit, the renderer dropped
  it and started its resource caches over, and every following frame,
  which then had to carry all images again, failed the same way. A frame
  now carries at most 24 MiB of new image pixels; images over that budget
  are left out of it and the renderer sends another frame right away with
  the next ones (images larger than 56 MiB alone are not shown). The page
  reports itself complete once all of them are out.
- Column flexboxes: an item with `aspect-ratio` and an `auto` height had
  the height of its contents instead of the one its width and ratio give
  (CSS Flexbox §9.2.3 B): CNN's lead images, a `<picture>` with
  `aspect-ratio: 16 / 9` holding only an absolutely positioned `<img>`,
  were zero pixels tall.
- Windows: a renderer sometimes failed to start ("cannot launch process:
  ... The system cannot find the file specified") when several browsers
  started and closed renderers at the same moment, leaving the tab blank
  (DevTools sessions then saw no Page/Network/Runtime events; the DevTools
  tests failed about one run in five). Windows deletes an AppContainer's
  object directory once no token of the container is left, and starting a
  process into the container fails until that completes. The browser now
  keeps the token of its first sandboxed renderer for its lifetime, so the
  directory stays; a launch that still meets the deletion (another
  browser's last renderer exiting at that moment) is retried briefly.
  Launch errors name the failing step and the executable.
- **Pages that rebuild content got slower the longer they ran**, and so did
  every later document in the same tab (Speedometer's later suites ran up
  to tens of times slower than on their own). Garbage DOM nodes were
  reclaimed only by the periodic collection between tasks, which rarely
  runs while a page renders frames, so the node arena grew to millions of
  slots; freed slots were then reused highest index first, which spread
  each new document over the whole arena, and the tables indexed by node
  index (computed styles, selector caches) and the renderer's per-update
  scans of the whole arena grew with it. Now nodes are reclaimed after a
  task or animation frame once 50,000 were created since the last
  collection (or twice the survivors), freed slots are reused lowest index
  first, `:nth-*` matching caches positions in a map, subresource
  discovery runs only after DOM changes and skips the arena scan when
  every image is in a document, and freeing a node no longer hashes it
  into empty side tables. A synthetic test (a new frame after 100 tasks of
  `innerHTML` churn) went from 36 s to 0.12 s; TodoMVC-jQuery alone, 10
  iterations: 2.3 s → 1.7 s per iteration.
- Inserting or removing an element now restyles its later siblings and
  their subtrees when selectors use `+` or `~` (`a + b > c` kept stale
  styles until the next full restyle); removals do so only when the
  removed element may match the compound left of the combinator.
- `CSS.supports(property, value)` parses the value with the style
  engine's parser (it ignored the value and checked a hand-written list of
  names), with custom properties, `!important` and case rules as the spec
  says; `CSS.supports(conditionText)` evaluates the condition the way
  `@supports` does. `CSSStyleDeclaration` has an attribute for every
  property the engine parses (and none for others), and
  `style.setProperty()` / `style.x = …` ignore values that do not parse,
  keeping the previous value, so fallbacks such as setting
  `display: -webkit-box` then `display: flex` work.
- CSS transitions start when `transition-*` and the new value are set
  together (the old style is the before-change style even when it had no
  transition properties).
- `getComputedStyle()` inside a size container resolves container query
  units and `@container` rules against the container's laid-out size
  even before the page's first layout. Unknown `@container` conditions
  are "unknown" (so `not (unknown)` no longer matches), and inline boxes
  are never size containers.
- Scripts in frames can query styles and geometry of their documents
  before the frame was first painted.
- `getBBox()` of an SVG element that is not rendered is an empty box at
  the origin.
- Scripts reading `arguments.callee.caller`, `f.caller` or `f.arguments`
  of a non-strict function no longer throw "'caller', 'callee', and
  'arguments' properties may not be accessed": they get the running call's
  arguments and caller, or `null`, as in Chrome (ansa.it's date code reads
  `Agg.arguments.length`).
- A crash ("already borrowed") when a script appended a medium-length
  string built by concatenation to itself (`s + s`).
- **"Aw, Snap!" after pressing Stop on a busy page.** Stop terminated a
  renderer that had not answered a liveness probe for 5 s, although it
  was only busy running one script task after another (a page such as
  cnn.com loading); a second Stop after the first one interrupted a slow
  script replaced the page with the crash page. Now only a renderer that
  sends nothing at all and stays silent for 3 s after a Stop is
  terminated, by a later Stop.
- Stop now ends the load at once: frames still loading kept the
  loading indicator spinning after Stop (on cnn.com, for good), and
  everything the stopped page requested afterwards (`fetch()`, images,
  scripts) was cancelled and never answered.
- Frames: `document.open()`/`write()`/`close()` on a same-origin frame's
  document from its parent works (it was ignored); a frame navigated away
  from a loaded page gets a new `Window` (the old page's globals and load
  listeners used to run against the next one); scripts in frames get real
  computed styles and element geometry (they read `""` and 0), and their
  `fetch()`/XHR resolve relative URLs against the frame's own document.
- `data:` URLs of scripts and of `fetch()`/XHR are decoded in the renderer,
  so large ones (over 2 MiB) load.
- Element geometry queries (`getBoundingClientRect`, `offset*`) no longer
  walk the whole fragment tree each time.
- `TextDecoder` supports UTF-16LE and UTF-16BE.
- ES modules are kept per realm: a page in a reused frame no longer gets
  modules (and their stylesheets) from the previous page.
- **Discarded frame windows are released.** When a frame navigates to
  another document or is removed, its window's timers, animation frame
  callbacks and queued messages are dropped, and its realm, global object
  and document become garbage once nothing else refers to them. They used
  to stay alive (and their timers kept running) for the rest of the page's
  life, so every navigation added to memory and garbage collection time:
  Speedometer, which runs all suites in one reused frame, got slower with
  every iteration (TodoMVC-jQuery: 2.4 s in a single iteration, 9.8 s on
  average over ten). CodeMirror's leftover timers also threw "There is no
  document." after the frame had moved on. What other windows still hold
  of a discarded window keeps working, and its `document` stays its own.
- Frame navigations behave as in browsers again now that a navigated
  frame gets a new `Window`: a navigation started before the previous one
  completed replaces it (a document that has not fired its frame's `load`
  yet is replaced in the same Window, as if it had never been installed;
  later navigations complete in a later task); `location.href = '#x'` in a
  frame is a fragment navigation
  (same document, `hashchange`); a discarded or replaced window is no
  longer a service worker client (a controlled frame's next document is
  one, with its own controller); `document.fullscreenEnabled` follows the
  `fullscreen` permissions policy in frames (`allow`, `allowfullscreen`,
  same-origin by default, also after the frame navigated elsewhere).
- **Range geometry is no longer quadratic.** `Range.getClientRects()` and
  `getBoundingClientRect()` (and copying and painting a selection) visit
  only the text inside the range instead of comparing every text box of
  the document with the range's ends by walking sibling lists, and
  boundary-point comparisons are O(depth). Speedometer's Editor-CodeMirror
  spent 16–18 s per iteration there.
- A node's index among its siblings is cached per parent (computed once
  after a change that moves children, kept by appends and removals of the
  last child), so live range and selection bookkeeping on every insertion
  and removal no longer walks long child lists.
- Forms on internal pages did nothing when submitted (history search and
  delete, bookmark import and export, every Settings form): GET forms to
  schemes the HTML spec's table does not list now add their query to the
  action URL, as Chrome does.
- Elements could stay frozen mid-transition (YouTube's player overlay and
  progress-bar scrubber, half-faded dialogs) when the transition ended in a
  frame that also had DOM changes: the incremental restyle did not visit
  them, so their end value was never applied.
- Text kept stale styles after an in-place animation update (carousels),
  which could make later paint-only updates of the same element miss it.
- Pages with cross-site iframes that make requests (ads, embeds) could
  get their whole tab killed ("Aw, Snap!" on a CNBC article): the network
  service saw the frame's origin as a site-lock violation. Requests of
  documents from other sites now go out with the opaque origin.
- A renderer that dies now says why in the log (protocol violation,
  invalid frame, exit code, terminated by the browser), and one that runs
  out of memory (the sandbox's per-process limit) shows "This page ran out
  of memory" instead of a bare crash page.
- `FileList` (e.g. `input.files`), `ImageData` and `ImageBitmap` can be
  stored in IndexedDB (the storage service rejected their serialized form).
- One start that ended during GPU startup (killed, or closed by the
  system) made every later start draw on the CPU until the next version.
  The GPU is now given up only after two such starts in a row, is tried
  again after a week, and Settings → Graphics says so and can turn it back
  on.
- Clicks, hovers and wheel input went to the wrong element where boxes
  overlap: hit testing searched later boxes first and ignored `z-index`.
  It now follows the painting order (stacking contexts, `z-index`, the top
  layer), so on YouTube's watch page the play button, the video and the
  settings gear get the clicks (the player is lifted above the app shell
  with `z-index: 1`), and the clicked player takes the keyboard focus
  for `k`, `j` and `l`.
- A press, its release and the click that arrived together could have the
  page's timers run between them when the press handler was slow, so a
  click on YouTube's video became a long press (2× speed) instead of
  pausing. Queued input is now handled before the page's tasks.
- The media elements of a page with iframes ran their tasks, text track
  updates and the controls' fullscreen button in whichever realm used
  media last (an iframe): events fired at the main document's `<video>`
  were made with the iframe's `Event` prototype, `<track>` changes reached
  the iframe's text track lists, and fullscreen used the iframe's
  document. Each element now uses its own document's realm.

## [0.1.0-alpha.5] - 2026-11-24

### Added

- **Canvas 2D, round 2.** `ctx.filter` with the CSS filter functions
  (`blur`, `brightness`, `contrast`, `drop-shadow`, `grayscale`,
  `hue-rotate`, `invert`, `opacity`, `saturate`, `sepia`) and
  `CanvasFilter` objects (Gaussian blur, colour matrix, component
  transfer, convolution, drop shadow); canvas layers (`beginLayer()` /
  `endLayer()`); `wordSpacing`; `rem` / `rex` / `rch` font sizes from the
  root element; `toDataURL()` / `toBlob()` / `convertToBlob()` encode JPEG
  (with `quality`) and lossless WebP besides PNG.
- **Canvas in workers.** `ImageData` and `ImageBitmap` can be sent with
  `postMessage` (and stored in IndexedDB); `ImageBitmap` and
  `OffscreenCanvas` can be transferred, so a worker can draw into a page's
  `<canvas>` after `transferControlToOffscreen()`. `createImageBitmap()`
  decodes `Blob`s, and `FontFace` fonts work for canvas text in workers.
- **Canvas security.** Drawing a cross-origin image fetched without CORS
  (directly, through a pattern, another canvas or an `ImageBitmap`) taints
  the canvas: reading it back (`getImageData()`, `toDataURL()`,
  `toBlob()`, `convertToBlob()`) throws `SecurityError`.
- WPT: `html/canvas/element` 77.9% (was 67.1%), `html/canvas/offscreen`
  86.2% (was 74.0%). `cargo xtask wpt` now serves `fetch()` / XHR, images
  and test fonts to window tests (with `.headers` files, the `header` /
  `status` / `sub` pipes and CORS between the test origins).

- **Page Visibility.** The browser tells each tab's renderer whether its
  page shows (the active tab of a window that is not minimized or covered;
  a tab moved to another window follows that window).
  `document.visibilityState` / `document.hidden` follow, for the top-level
  document and its frames, and `visibilitychange` fires (also when a frame
  is removed). A hidden page runs no `requestAnimationFrame` callbacks and
  no CSS animations, renders no frames and sends none to the browser, which
  keeps showing the last one, so switching back is instant; shown again, it
  renders at once. Its `setTimeout` / `setInterval` timers run at most once
  a second, aligned (like Chrome; workers are not throttled). A page opened
  in a background tab loads without rendering until it is shown. WPT:
  `page-visibility` added to `cargo xtask wpt`.

### Changed

- **Generational garbage collector** in oxide-js: young objects are
  collected in short minor collections, old ones only in full ones. GC
  time on microsoft.com fell from 579 to 366 ms per load (18.8 % → 12.4 %
  of script time); the longest pause from 88 to 37 ms on ansa.it.
  `OXJS_GC_GENERATIONAL=0` restores the old collector.
- **Background tabs no longer slow everything down.** With four tabs
  (ansa.it, Wikipedia, a GitHub repository, a DuckDuckGo results page) and
  the GitHub tab in front, idle: the browser process used 24–32 % of a core
  and 1.3–1.5 GB of private memory, two background renderers 38–46 % each;
  now the browser uses 0.9 % and 626 MB, every renderer under 1 %. With
  eight tabs after ~20 navigations: browser 44–48 % → 1.2 % CPU, 1.9 GB →
  1.07 GB (peak 2.2–2.4 → 1.5 GB); renderers up to 98 % → at most 1 %.
- **Frames carry what changed.** A frame sends only the top-level display
  items that differ from the previous frame's (common prefix and suffix are
  reused), a frame identical to the last one is not sent, and installed
  system fonts are named instead of copied (the browser maps the same
  font file; only web fonts and images travel, each once per renderer).
  Loading ansa.it transferred 156 MB in 118 frames (80 MB of it fonts and
  images, the largest frame 57 MB); now 50 MB (47 MB images and web fonts,
  the largest frame 43 MB), about 30 KB per later frame. The browser
  releases a document's fonts and images when the renderer shows the next
  document, and keeps at most 64 MB of images that the current frame does
  not use per renderer (animated images and canvases make new images all the
  time). `RUSTOMIUM_TRACE_FRAMES=1` logs every frame's transfer.
- **Only the viewport is drawn.** Display list items (and clipped groups)
  outside the window are no longer encoded for Vello: the browser drew the
  whole document every frame, which also sized its GPU buffers for the
  whole page. A Wikipedia article now costs the browser 622 MB instead of
  1154 MB and a third of the CPU time to load; the GPU device asks wgpu to
  favour memory over speed (the idle browser window: 477 MB instead of
  623 MB, almost all of it the GPU driver; 15 MB on the CPU path).

### Fixed

- **"Aw, Snap!" on ansa.it and other sites with third-party frames.**
  A cross-site frame (such as a cookie-consent dialog) that used storage
  made the browser terminate the whole tab's renderer as a security
  violation. Such frames now get storage partitioned by the top-level site
  (as in Chrome); service workers stay first-party only.
- **The window froze on pages with many translucent or clipped layers.**
  Vello's GPU buffers have fixed sizes, and a frame that overflows one of
  them (typically its blend stack, with layers nested more than four deep
  over a large area) is not drawn at all: the window kept showing the
  previous frame, so switching to such a tab (ansa.it) seemed to do
  nothing, tab strip included, for as long as the page was shown. Layers
  are now only as large as what they draw (an opacity group got a layer
  covering the whole window), opaque and invisible groups and clips that
  cover the visible area get none (ansa.it: 273 layers covering 1.5 million
  tiles → about 60 covering 0.1 million), and a frame that still would not
  fit is drawn on the CPU instead (also in `TextureRenderer` when the
  target allows it). `RUSTOMIUM_TRACE_REDRAW=1` logs every redraw with its
  cost.
- A tab's frame no longer repaints the window while that tab is in the
  background.
- `Response.blob()` and `XMLHttpRequest` with `responseType = "blob"` work.
- `structuredClone(value, { transfer })` transfers in pages that had not
  used workers or message channels yet.
- `drawImage()` with a source rectangle reaching outside the image clips
  it, and the destination rectangle in proportion, as HTML specifies.

## [0.1.0-alpha.4] - 2026-11-23

### Added

- **WebAssembly.** The whole `WebAssembly` JavaScript API in pages and
  workers, including `instantiateStreaming` and sending modules with
  `postMessage`. Modules are compiled to machine code with Cranelift when
  they are created (an interpreter runs them where that is not possible,
  or with `--no-jit`). Supported: the MVP, multi-value, bulk memory,
  reference types, multiple memories, SIMD (interpreted). Not supported
  yet: threads, exception handling, tail calls, 64-bit memories, GC types.
- **Canvas 2D.** `<canvas>` and `OffscreenCanvas` (also in workers) with
  `CanvasRenderingContext2D`: transforms, solid colours, linear, radial
  and conic gradients, patterns, all `globalCompositeOperation` modes,
  shadows, line styles and dashes, paths and `Path2D` (including SVG path
  data), clipping, hit testing, text with `measureText()`, `drawImage()`,
  `ImageData` / `getImageData()` / `putImageData()`, `ImageBitmap` and
  `createImageBitmap()`, `toDataURL()` / `toBlob()` (PNG). Drawing is
  rasterized on the CPU with Vello CPU into a bitmap the page paints like
  an image; it works in the sandboxed renderer and in `--single-process`.

### Changed

- **Faster scripts on real pages.** Functions are compiled on their first
  call, compiled code is reused for repeated scripts, `eval` and iframes,
  regular expressions compile faster and are shared, common `RegExp` and
  `String` methods take fast paths, the parser is about 20% faster, and
  garbage collection between tasks runs less often. Script time during
  page loads fell by 25–60% on the measured sites (for example ansa.it
  2.1 s → 1.6 s, microsoft.com 1.5 s → 0.84 s, github.com 168 → 58 ms).
- `getElementById`, named access on `window`, base URL resolution and live
  collections keep their indexes across unrelated DOM changes.
- A canvas's `width` and `height` attributes no longer act as CSS sizes
  (they set the bitmap size, as the HTML spec requires).

### Known issues

- Peak memory of a page load is up to 15% higher (syntax trees kept for
  lazy compilation, cached code).
- Canvas 2D has no `filter`, layers, wide-gamut canvases, JPEG/WebP export
  or GPU acceleration; WebGL is not implemented.
- The JIT and WebAssembly compiler have been tested on Windows only.

## [0.1.0-alpha.3] - 2026-11-23

### Added

- **Baseline JIT for JavaScript, on by default.** oxide-js compiles hot
  functions with Cranelift on background threads; the interpreter keeps
  running until the code is ready. `--no-jit`, the `javascript_jit` pref
  or `OXJS_JIT=0` turn it off; where a platform forbids executable
  memory the browser falls back to the interpreter.
- **Unresponsive-page detection.** A tab whose renderer stops answering
  shows "This page is not responding"; Esc or Stop ends it and Reload
  starts a new renderer.
- **Cross-tab workers.** `BroadcastChannel`, `SharedWorker` and
  transferred message ports work across tabs; service workers gain
  navigation preload, `Service-Worker-Allowed`, iframe interception and
  timeouts for stuck workers.
- **Testbench.** `cargo xtask testbench` reports page-load, JavaScript
  speed and conformance; `cargo xtask sitecompat` screenshots a site
  list; `cargo xtask bench loadtime` / `jitspeed` measure page loads and
  the JIT.

### Changed

- **JavaScript 4-5x faster than alpha.2:** a rewritten interpreter
  (inline caches, fast calls, ropes, compiler peepholes) plus the JIT.
  SunSpider 23.7 ms (was about 135 ms), JetStream subset 127 ms (was
  about 640 ms).
- **Faster page loads.** Incremental layout and restyle (including
  shadow DOM and container queries), a preload scanner, styles and fonts
  ahead of images, cheaper `:has()` and custom properties, and the
  Windows segment heap. ansa.it loads in about 3.5 s instead of 5.5 s on
  the recorded corpus; github.com in 0.35 s instead of 0.92 s.
- `performance.now()` is a real monotonic clock with per-frame time
  origins.

### Fixed

- Pages that never go idle (message loops) no longer freeze their tab.
- ti.com renders (`document.currentScript` during the script's
  microtasks; observable `adoptedStyleSheets`); apple.com's navigation
  bar shows (computed custom properties); microsoft.com renders.
- Form submission no longer recurses from an `invalid` listener;
  terminated workers release IndexedDB connections; `register()` no
  longer applies `updateViaCache` before the script is fetched; event
  handler attributes use their own document as the incumbent.
- macOS: renderer sockets are no longer inherited by unrelated child
  processes.

### Known issues

- JavaScript is still 30-50x slower than Chrome; JS-heavy sites are
  dominated by script time.
- The JIT is tested on Windows only; Linux and macOS are reasoned from
  code (the interpreter fallback is automatic).
- macOS remains Tier 2; a multi-process screenshot test still differs
  there.

## [0.1.0-alpha.2] - 2026-11-22

### Added

- **Downloads.** Toolbar button with progress and a downloads bubble, a
  `rustomium://downloads` page, pause and resume (HTTP `Range`), retry and
  cancel, safe file naming, warnings for dangerous file types (keep or
  discard), and Mark-of-the-Web on Windows so SmartScreen applies. `Ctrl+J`;
  `Ctrl+S` saves the page.
- **Password manager.** "Save password?" and "Update password?" prompts, a
  sign-in dropdown drawn by the browser (not the page), a password generator,
  and a `rustomium://passwords` page with search, edit, CSV import and export.
  Passwords are stored encrypted (AES-256-GCM, key protected by DPAPI on
  Windows) and are only offered to the site they belong to; a renderer that
  asks for another site's passwords is terminated.
- **HTTP disk cache** following RFC 9111 (freshness, revalidation, `Vary`),
  partitioned per site, with LRU eviction and a size limit in Settings. The
  sandboxed network process never touches the disk. Reload revalidates,
  `Ctrl+Shift+R` / `Shift+F5` bypass the cache, and "Clear browsing data >
  Cached files" empties it. Private windows keep it in memory only.
- **Web workers and service workers.** Dedicated and shared workers on their
  own threads, `MessageChannel`, `BroadcastChannel`, transferable buffers and
  ports. Service workers with install/activate, `fetch` interception, Cache
  API and offline pages.
- **CSS animations and transitions** on a real timeline (easing, events,
  transitions on `:hover`); `element.animate()` uses the same engine.
  Animating `transform`, `opacity` and colours does not re-lay out the page,
  and idle pages draw no frames. `prefers-reduced-motion` media feature.
- **Container queries:** `@container`, `container-type`, `container-name` and
  the `cq*` units.
- **`document.cookie`** and the Cookie Store API, with per-site rules enforced
  by the network service (HttpOnly cookies stay hidden from pages).
- A real app menu (the ⋮ button) and new Settings sections for Downloads,
  Cache and Passwords. `Ctrl+H` opens History.

### Changed

- Slow scripts: instead of stopping a script after 5 s, the browser shows a
  non-blocking "page is slow" notice and stops the script at 30 s
  (`--script-timeout` to change it).
- Faster restyles: style rules are indexed by attribute name, `:root` and
  simple `:is()`/`:where()` selectors.

### Fixed

- DuckDuckGo's logo size, GitHub's home page (hero, sign-up form), Reddit and
  Amazon (their bot checks now complete), Google and YouTube consent dialogs,
  and Apple's animated banner.
- Inline-style numbers below 1 were serialized without the leading zero
  (`.55`), which sent some scripts down old-IE code paths.

### Known issues

- Stack Overflow stays on its Cloudflare check (it needs WebRTC, canvas and
  WebGL, which are not implemented yet).
- Microsoft's home page takes 15–18 s of script before it renders.
- Workers and `BroadcastChannel` don't reach other tabs; downloads started by
  a form `POST` or a `blob:` link are not supported.
- Redirecting output to `NUL` (`2>NUL`) breaks multi-process runs on Windows;
  redirect to a file or use `--single-process`.

## [0.1.0-alpha.1] - 2026-11-21

First alpha: Windows installer and portable zip, Linux AppImage.
