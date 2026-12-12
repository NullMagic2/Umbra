<!--
Module: hex_toolkit.documentation.architecture
Purpose: Explain the pure Rust GTK3 conversion and its module boundaries.
Created: 2026-10-05
Architecture: Adapted from the FreeDOS PC-98 project's two-section architecture
format. STYLE_GUIDE.md owns coding rules; the generated HTML owns progress.
Note: Do not modify OVERVIEW unless explicitly requested by the user.
-->

## OVERVIEW

Hex Toolkit is an incomplete GTK3-compatible library implemented in pure Rust.
It contains no retained GTK C code, GTK/GLib bindings or legacy GTK fallback.
Modules separate widget ownership, layout, callbacks, asynchronous work and rendering.
Unsafe external Vulkan and Linux audio driver calls stay in documented private boundaries.

Rendering defaults to Vulkan when available, with parallel recording and explicit fallback identity.
Color profiles, fractional geometry, Windows dialog order and guarded scrolling share typed APIs.
Own mixer and asynchronous audio controls include PulseAudio compatibility and optional PCM ramps.
Full GTK3 classes, accessibility, text shaping, native integration and platform parity remain unfinished.

Testing is paused: new source remains uncompiled and receives no testing credit.
The report fingerprints source and separates implementation from historical executed evidence.
C-runtime replacement is deferred; Rust dependencies still use external OS/runtime services.
Keep OVERVIEW at 2–3 paragraphs of four source lines each; change this format only when requested.

## TREE

```text
hex-toolkit/
├── ARCHITECTURE.md       This overview and annotated tree
├── STYLE_GUIDE.md        Adapted reusable coding and documentation rules
├── Cargo.toml           Rust 2024 library manifest; audited Rust dependencies
├── Cargo.lock           Audited lock graph; latest additions await Cargo resolution
├── COPYING              Upstream LGPL license text, not implementation code
├── src/
│   ├── lib.rs           Public library exports and unsafe default denial
│   ├── identity.rs      Private checked owner identity allocation
│   ├── localization.rs Shared language/filename charset caches, bounded runtime conversion, numeric decimals, locale collation and GNU MO/paper metadata
│   ├── variant.rs      Owned action values, bounded variant text syntax and container type inference
│   ├── signal.rs        Typed disconnectable callbacks, blocking, stoppable emission and reentrant handler snapshots
│   ├── gdk_keymap.rs   Owned XKB/core mappings, consumed modifiers, native keymap queries and direction changes
│   ├── settings.rs     Display-shared settings, queued inputs, source priorities and widget consumers
│   ├── toolkit_init.rs gtk_init family, default display opening, settings/theme installation and gtk_test helpers
│   ├── places_sidebar.rs Owned location rows, filters, shortcuts, open actions and ordered drag/drop handlers
│   ├── numerable_icon.rs Owned icon badges, profiled raster composition and weak Image consumers
│   ├── shortcuts_window.rs Shortcut/search bodies, owner-window accelerator watches and close/search actions
│   ├── handle_box.rs   Actual dock/floating child ownership, local snapping and class callbacks
│   ├── icon_theme.rs   Explicit theme assets, symbolic PNG recoloring and asynchronous owned decoding
│   ├── legacy_style.rs Screen/RC styles, replaceable primitives, shared CSS gadget clips/icon images/shadows, frames/arrows, split-cursor policy and typed icon pixels
│   ├── accessibility.rs Owning container cells, model-qualified renderer cells, cache/class dispatch and relations
│   ├── gdk_values.rs    Explicit atom tables and owned 16-bit legacy color values
│   ├── gdk_desktop.rs   Weak native binding, inherited cursor themes, scale-specific cached cursor refresh and seat grab release
│   ├── gdk_offscreen.rs  Owned offscreen pixels/surfaces, embedding links and shared effective ancestry
│   ├── gdk_window.rs    Logical/root ownership, X11 shapes/hints/backgrounds, raster frames, input simulation and event filters
│   ├── invisible.rs     Owning InputOnly selection roots, actual native screen and lifecycle
│   ├── gdk_program.rs   Explicit program options, backend admission and native window defaults
│   ├── gdk_cairo.rs     Pure Rust raster contexts, shared byte-alpha conversion, frame-qualified paths/clips/sources and surfaces
│   ├── gdk_gl.rs        Explicit shared GL contexts and isolated system EGL pbuffer ownership
│   ├── gl_area.rs       Actual GL framebuffer widgets, callbacks and profiled readback composition
│   ├── gdk_drag.rs      XDND, RGBA-first owned drag windows, icon frames, data reads and completion
│   ├── application.rs   Application/window ownership, menus, accelerators and asynchronous session controls
│   ├── app_chooser.rs   Explicit application catalogs and concrete chooser controls
│   ├── clipboard.rs     Display-qualified providers, native target/locale queries and nested main-loop waits
│   ├── status_icon.rs   StatusNotifier snapshots, native Plug tray observations and caller-thread events
│   ├── popover.rs       Anchored content, mapped strong default restoration, modal grabs and Stack-backed submenu pages
│   ├── menu_button.rs   Toggle popup control over actual Menu/Popover bodies
│   ├── printing.rs      Callback pagination, real preview observers, deferred pages and PDF export
│   ├── gdk_device.rs    Native imports, root/window core/XI2 observations, no-output motion queries, seat grabs, tools and pads
│   ├── switch.rs        Delayed backend requests, caller-clock handle travel and geometry
│   ├── progress_bar.rs  Fraction/text/activity state, cadence and styled source geometry
│   ├── check_button.rs  Shared toggle body with mixed state and check/radio indicator presentation
│   ├── lock_button.rs   Observable permissions, cancellable asynchronous requests and actual Button updates
│   ├── link_button.rs   Actual Button, URI/visited state, handled link hooks and explicit open completion
│   ├── search_entry.rs  Entry realization, inherited search bindings, caller-clock debounce and search actions
│   ├── search_bar.rs    Revealer property phases, canonical notifications, weak Entry hooks and toolbar layout
│   ├── calendar.rs      Explicit dates/cells, details, keyboard focus and callback geometry
│   ├── local_time.rs    TZ/TZif local time and glibc LC_TIME data for today and week start
│   ├── radio_button.rs  Weak exclusive groups and recursive peer selection
│   ├── menu.rs          Owning shells/items, popup input/touch/keyboard state, mnemonic ancestry, grab-transfer windows, retained placement, attachments and tearoff sessions
│   ├── cell_renderer.rs Typed cell classes, ordered solid/gradient paints, text/toggle rendering, Entry editing and model attributes
│   ├── cell_area.rs     Shared renderer ownership, mixed-paint contexts/focus, Entry editors and model-backed CellView
│   ├── tool_item.rs     Concrete tool controls, shared packing, actual Button content trees, shell policies and palette drag binding
│   ├── info_bar.rs      Owned actions, message CSS/accessibility, primary-press defaults and close dispatch
│   ├── action_bar.rs    Owned start/end actions and replaceable centered content
│   ├── statusbar.rs     Context-qualified message stacks, real Label updates and class callbacks
│   ├── tree_view_column.rs Actual headers, packed cells, model sorting and cell geometry
│   ├── spin_button.rs   Numeric Entry, locale/Unicode conversion, update policies and activation class prefixes before inherited default routing
│   ├── dialog.rs        Owned dialogs, settings-bound headers/actions, native routing and recursive waits
│   ├── mount_operation.rs Owned password/question/process prompts, parent/screen services and asynchronous replies
│   ├── about_dialog.rs  Owned metadata, lazily built credit/license pages and explicit URI requests
│   ├── dialog_actions.rs Semantic action order and lower-right logical button layout
│   ├── dialog_buttons.rs Actual owning buttons, explicit responses, local input and paint captures
│   ├── context.rs       Local futures, main loops, nested waits, priority sources, timer/wait cancellation, event histories and native window registrations
│   ├── desktop_bus.rs   Safe bounded D-Bus wire messages and explicit session transport
│   ├── desktop_settings.rs Hexface settings-provider leases and retained/native capability handoff
│   ├── xfconf.rs        Typed Xfconf values, locks, resets, default bindings and polled changes
│   ├── desktop_scale_bridge.rs Selected appearance/scale publication through the typed Xfconf client
│   ├── desktop_installation.rs Managed Hexface installation, owned targets and failure rollback
│   ├── desktop_panel.rs Native panel control requests, completion and persistent launcher items
│   ├── desktop_shell.rs Display-qualified tasks, workspace actions and component preferences
│   ├── desktop_wm.rs    Native Hexface X11 frames, client states, workareas and snap integration
│   ├── desktop_snap.rs  Typed layouts, constrained placement, previews and floating restoration
│   ├── uri_launcher.rs Asynchronous portal URI opening, parent identity, response codes and Close on cancellation
│   ├── desktop_notifications.rs Owned notification images/actions, futures and global/product suppression
│   ├── system_tray.rs   Native StatusNotifierItem registration, properties and deferred input
│   ├── layout.rs        Native Rust natural-allocation behavior port
│   ├── widget/          Base widget state, Label/Button bodies and grouped WidgetState behavior
│   │   ├── mod.rs       Base state, lifecycle, class construction, parent claims and shared widget types
│   │   ├── label.rs     Concrete Label class, render services, measurement and mnemonic registration
│   │   ├── button.rs    Concrete Button/ToggleButton classes, caption/image content and activation
│   │   ├── signals.rs   Event dispatch, notify/child-notify, properties, actions and accelerators
│   │   ├── focus.rs     Focus, default, keyboard navigation, activation and mnemonics
│   │   ├── tooltip.rs   Tooltips, keyboard tooltip service, help and lazy accessibility objects
│   │   ├── state.rs     State flags, sensitivity, visibility, opacity and child visibility
│   │   ├── frame.rs     Size requests, allocation, layout queueing, frame clock and drawing
│   │   ├── native.rs    Native realization, windows, screens, input masks and parenting
│   │   ├── style.rs     Style classes, CSS nodes, style contexts, text contexts and layouts
│   │   └── dnd.rs       Selections, drag sources/destinations and drop data
│   ├── event_controller.rs Owned controllers, descendant/sibling native coordinate mapping and grab/sensitivity crossing delivery
│   ├── gesture.rs       Weak grouped sequence recognition, drag/pan/zoom and caller clocks
│   ├── list_box.rs      Owned rows, actual layout/cursor actions and ListModel factory binding
│   ├── flow_box.rs      Actual wrapping child layout, cursor actions and model factories
│   ├── color_chooser.rs Actual color controls, shared Settings palettes and screen-aware save hooks
│   ├── scale_button.rs Owned numeric popup controls, page-step buttons and explicit icon provider
│   ├── alignment.rs     Actual child class measurement/allocation, padding and fill policies
│   ├── unicode_normalization.rs Pinned Unicode normalization, composition and full case folding
│   ├── keysym.rs        Attributed legacy/Unicode symbols and qualified paired case conversion
│   ├── accelerator.rs   Key syntax, native group-aware bindings, callback groups and shortcut sections
│   ├── resources/gestures/ Unmodified upstream gesture PNG data, decoded and recolored by Rust
│   ├── action.rs        Actions/groups, Activatable factories, weak proxy records, incremental UI merges, hidden boundaries and tearoff/filler controls
│   ├── widget_tree.rs   Owned ordered hierarchy, reparenting and inherited properties
│   ├── widget_object.rs Shared Rc bodies, weak recovery, declared activation signals/typed receipts, action interfaces and child traversal
│   ├── widget_inspection.rs GTK-compatible inspection utilities over actual shared widget value interfaces
│   ├── xml.rs          Shared bounded XML arena, entities and streaming rich-text markup
│   ├── builder.rs      UI XML/files, custom Buildable hooks, object registries and callback symbols
│   ├── builder_classes.rs Built-in Builder class table: constructors, properties, children and signals
│   ├── widget_paint.rs  Scalar/shaped selection, Label placement/mnemonic visibility, link colors, clipped profiled raster images and mapped batches
│   ├── widget_box.rs    Box packing/CSS order, awaitable center replacement and committed allocations
│   ├── widget_box_measure.rs Contextual ordinary/center provider queries, per-operation caches and Box geometry
│   ├── fixed.rs          Fixed children and virtual Layout canvas with fractional scroll adjustments
│   ├── overlay.rs        Owning stacked children, main-only requests and pass-through picking
│   ├── event_box.rs      Owned child/X11 lifecycle and child geometry; windowed painting remains partial
│   ├── notebook.rs       Owning content/tab pages, class/page callbacks and header/content geometry
│   ├── container.rs      Class-dispatched real child admissions, packing, focus and border allocation
│   ├── assistant.rs      Concrete wizard pages, guarded flow and Windows-order action buttons
│   ├── tree_view.rs      Model-backed rows/headers, stable selection and deferred/animated scrolling
│   ├── icon_view.rs      FlowBox/CellArea item bodies and model-qualified selection/layout
│   ├── font_chooser.rs   Font catalogs, chooser controls, dialog headers and retained CSS on real FontButton caption Labels
│   ├── drawing_area.rs   Guarded draw callbacks, owned mixed paints/strokes and linear-sample scene preparation
│   ├── css.rs           Bounded CSS, sibling/negation selectors, scoped border/outline/image values, icon sources/transforms and URL identities
│   ├── css_image.rs     CSS image values: url, gradients, cross-fade, icon-theme images and layered backgrounds
│   ├── css_animation.rs CSS transitions and @keyframes animations on the frame clock
│   ├── resource_registry.rs Per-thread g_resources list: registered bundles plus builtin toolkit resources
│   ├── style_context.rs Acyclic CSS parents, menu gadget siblings, settings/DPI font values, frozen captures and change watches
│   ├── style_values.rs  Symbolic expressions, isolated Windows color reads and typed state styles
│   ├── widget_layout.rs Shared layout policy and GTK base signed geometry adjustments
│   ├── grid.rs          Owning grid/table layouts, typed properties and per-track geometry
│   ├── grid_layout.rs   Static GTK-derived track requests, allocation, baselines and RTL
│   ├── grid_measure.rs  Contextual provider passes, base policy and per-operation child caches
│   ├── paned.rs         Owned panes, async parenting, focus history, divider CSS and native viewports
│   ├── paned_layout.rs  GTK divider computation and independent viewport/content geometry
│   ├── paned_measure.rs Explicit contextual pane requests, base adjustment and allocation commits
│   ├── revealer.rs      Concrete child ownership and explicit caller-frame transitions
│   ├── revealer_layout.rs Padding/bin geometry, contextual requests and Revealer allocation commits
│   ├── stack.rs         Owning page class, measurement/allocation, weak focus restoration and scaled live transition captures
│   ├── stack_switcher.rs Actual radio controls, weak Stack binding and page metadata/selection sync
│   ├── stack_sidebar.rs Scrolling page labels and bidirectional Stack selection
│   ├── tooltip.rs       Owned Label/Image/custom tooltip content and pointer-area policy
│   ├── misc.rs          Shared alignment/padding and actual directional Arrow geometry
│   ├── button_box.rs    Button grouping, normalized requests and real child class allocations
│   ├── model_button.rs Concrete menu-style content and explicit checked/iconic indicator painting
│   ├── vector_path.rs   Bounded curves, rectangular clipping, filled-path intersection, flattening and exact line predicates
│   ├── font.rs          Owned TTC/OTC faces, static OpenType maps/metrics, numbered composite attachments and bounded quadratic/CFF1 cubic paths
│   ├── font_kerning.rs  Owned legacy horizontal pair/class tables and ordered adjustments
│   ├── text_run.rs      Scalar/exact-font shaping, shared line spacing/justification, empty tabs and glyph fills
│   ├── window.rs        Owning chrome, weak initial focus, clear/install focus phases, device deliveries, direct/action activation, Label/mnemonic visibility timers and native window controls
│   ├── inspector.rs     GTK's interactive debugger window, its warning dialog and debug settings
│   ├── window_group.rs  Window domains, retained ordinary/device grabs, ordered native crossings and child-first stack notifications
│   ├── header_bar.rs    Custom widgets, synced titles, source decoration plans and explicit control requests
│   ├── text_layout.rs   Shared itemization, aligned tabs, decorations, wrapping, source maps and fixed-unit cursor rectangles
│   ├── vector_render.rs Bounded solid/gradient/cropped image paints, interpolation policies and ordered bins
│   ├── vector_queue.rs  Typed render workers, RGBA/ICC/DMA_BUF ownership, three-slot scheduling and latest-pending supersession
│   ├── vector_cpu.rs    Parallel paint/image sampling, valid-circle roots, profile resolve and optional CPU ICC encoding
│   ├── vector_transform.rs Affine paths and linear/radial fields with rational scene scaling
│   ├── vector_stroke.rs Bounded cap/join/dash union geometry for one NonZero fill
│   ├── frame.rs         Owning Frame/AspectFrame slots, border CSS, layout and drawing
│   ├── frame_layout.rs  Source-derived frame geometry and contextual requests
│   ├── viewport.rs      Owned outer/view/bin windows, child/adjustment lifecycle and scroll geometry
│   ├── scroll_event.rs  Weak local scroll controller, bounded sequence history and velocity hooks
│   ├── scrolled_window.rs Coherent viewport/scrollbar ownership, visibility settling, touch gestures and kinetic motion
│   ├── kinetic_scroll.rs Fractional caller-clock decay/edge return, overshoot and position/velocity caps
│   ├── size_group.rs    Typed properties/notifications, weak memberships and transitive peer requests
│   ├── adjustment.rs    Finite numeric state, page clamping and typed observers
│   ├── range.rs         Nonanimated range actions, direction and weak source forwarding
│   ├── scale.rs         Concrete scale numeric policies, marks and source value/slider geometry
│   ├── scale_input.rs   Explicit pointer/key mapping, source frames and weak drags with grab offsets
│   ├── scrollbar.rs     Concrete source thumb/stepper geometry, shared axes and local input with Range drag leases
│   ├── separator.rs     Windowless separator classes, CSS measurement and clipped vector painting
│   ├── expander.rs      Concrete title/content ownership, disclosure gating, box-gadget layout and triangle frames
│   ├── spinner.rs       Windowless styled widget class, caller clock frames and shared faded vector spokes
│   ├── level_bar.rs     Finite levels/offsets, conservative layout intent and physical block rectangles
│   ├── editable.rs      Shared UTF-8 buffers, buffer replacement, independent endpoints and committed callbacks
│   ├── text_buffer.rs   Tagged edits, live range-copy callbacks, gravity marks and resolved attributes
│   ├── text_buffer_format.rs Native rich-text tagset encoding/decoding, live tags and embedded images
│   ├── cursor_blink.rs  Shared Entry/TextView caller-loop caret cadence, runtime loop timers and inactivity policy
│   ├── text_bidi.rs       Shared Unicode16 bidi classes, paragraph resolution and visual runs
│   ├── text_boundaries.rs Unicode16 letter/number categories and cursor/word/sentence/line maps
│   ├── im_context.rs    Owning IM classes, bounded compose includes and real Entry bindings
│   ├── im_context/compose_data.rs Builtin compose sequences generated from libX11's Compose table
│   ├── text_view.rs     Buffer-backed editing, run-last editable actions, visual text/image/anchor spans and per-font decorations
│   ├── text_attributes.rs Raw colors, resolved tag styles, exact-font metrics and line-owned decorations
│   ├── text_markup.rs   Shared markup decoding, style/link spans and mnemonic positions
│   ├── text_tag.rs      Ordered factories, original admissions, detailed notify queues and table priorities
│   ├── entry.rs         Shared editing, retained run-last activation/default classes, timed caret paint, IM attributes, shaped tabs and clipboard/popup services
│   ├── tree_path.rs     Owned row-index values and checked navigation
│   ├── list_model.rs    Typed flat rows, stable handles and committed order changes
│   ├── column_store.rs  Dynamic columns, persistent iterators, shared locale sorting, sort reorders and public row notifications
│   ├── tree_model.rs    Typed hierarchy, cached sibling positions, subtrees and strong row references
│   ├── tree_model_sort.rs Eager sibling sorting, stable source/proxy mappings and owned historical snapshots
│   ├── tree_model_filter.rs Predicate visibility, virtual roots, column services and eagerly rebuilt projections
│   ├── selection_data.rs Bounded text/URI/atom/PNG values, multibyte/extended Compound Text with owned private Big5 mappings and portal URI reads
│   ├── list_selection.rs Stable-handle selection policy and weak source reconciliation
│   ├── combo_box.rs     Stable selections, actual CellViews, owned Menu trees and explicit native popup binding
│   ├── entry_completion.rs Owned model matches, actions, renderer bindings and Entry prefix dispatch
│   ├── emoji_completion.rs Entry emoji completion popover over GTK's emoji names
│   ├── emoji_completion/emoji_data.rs Builtin English emoji table from GTK's emoji resource
│   ├── text_handle.rs   Touch selection handles in shaped popup windows
│   ├── magnifier.rs     Text magnifier shown above the touch selection handles
│   ├── icon_set.rs      Icon source policies, semantic sizes, premultiplied byte effects and owned variant factories
│   ├── print_settings.rs Printing values, native/supplied paper defaults, raw-byte files and page data
│   ├── recent.rs        Recent metadata, encoded filename display, caller-loop XBEL storage, chooser dialogs and Action menus
│   ├── file_filter.rs   Ordered file/recent rules, MIME relationships, UTF-8 globs and XDG MIME databases
│   ├── file_chooser.rs  Owned chooser controls, async files/folder creation and native-dialog semantics
│   ├── widget_path.rs   CSS ancestry/types/classes/state, regions and immutable sibling paths
│   ├── gdk_event.rs     Typed events, no-output motion requests, native serial-qualified hint rearming and explicit queues
│   ├── geometry.rs      Bounded dimensions and checked half-open pixel rectangles
│   ├── damage.rs        Inline conservative fractional invalidation and explicit full cap
│   ├── surface.rs       Owned CPU pixels/alpha masks, bounded byte blur, clipped compositing and blits
│   ├── png.rs           Bounded static PNG codecs, Adam7, DEFLATE and RGB ICC subset conversion
│   ├── jpeg.rs          Baseline and progressive JPEG decoding and baseline encoding
│   ├── image_save.rs    BMP, TIFF and ICO writers for pixbuf saving
│   ├── gif.rs           Animated GIF decoding
│   ├── xpm.rs           XPM image decoding
│   ├── svg.rs           SVG rendering on the vector backend with symbolic icon recoloring
│   ├── pixdata.rs       Bounded raw/RLE GdkPixdata headers, row storage and owned RGB(A) resource pixels
│   ├── image.rs         Owned raster widgets, pixops scaling, PNG/Pixdata loading, URL caches and profiled painting
│   ├── box_layout.rs    Visible child measurement and bounded box allocation
│   ├── input.rs         Weak targets, click-focus capture, focused text actions and original Label copy preparation
│   ├── color.rs         Bounded fractional RGB parsing, profile tagging, D65 transforms and blending
│   ├── icc.rs           Bounded RGB matrix/TRC profiles, relative D50 transforms and inverse-work metadata
│   ├── managed_renderer.rs Explicit final policy, bounded exact-profile packing cache and separate default readback
│   ├── scaling.rs       Exact fractional scale, edge snapping and outward damage
│   ├── vulkan.rs        Driver lifetimes, staged transfer/compute rendering, worker recording and reusable upload/readback pairs
│   ├── vulkan/compute.rs Cached shader pipeline, ordered layers and reusable device-local uploads/readback
│   ├── vulkan/vector_compute.rs SPIR-V cache, shared cropped image sampling, paired geometry/ICC uploads and parallel recording
│   ├── vulkan/dma_buf.rs Exact-format GPU export, owned ICC profiles, descriptors and retirement
│   ├── vulkan/presentation.rs Retained window/display surfaces, orientation/alpha policy and native timing
│   ├── vulkan/presentation/vector.rs Same-device staged/direct uploads, allocation fallback, caches and quarantine
│   ├── vulkan/presentation/color.rs Bounded exact ICC matrix/TRC shader payload and output identity
│   ├── vulkan/presentation/vector/flights.rs Three independent GPU slots, shared shader words and optional timing
│   ├── vulkan/tiles.rs  Safe bounded sparse tile indices and explicit flat policy
│   ├── renderer.rs      Default Vulkan, worker shader preparation, CPU fallback, explicit GPU ICC and scale
│   ├── frame_queue.rs   Persistent render thread, owned futures and backpressure
│   ├── presentation_worker.rs Automatic native pacing, three-flight request limit, FIFO control barriers and retained close outcomes
│   ├── frame_pacing.rs  Rational pacing, phased frame clocks and bounded presentation timing history
│   ├── audio.rs         Distinct virtual/HDA speaker layouts, own mixer and deferred controls
│   ├── audio_inventory.rs Identity/hotplug discovery and explicit asynchronous per-card activity qualification
│   ├── audio_policy.rs  V1/V2/V3 preferences, exact HDA rear-center identities and explicit inventory resolution
│   ├── audio_direct.rs  Scoped modes, guarded commits, explicit control locks and retired-service handoff
│   ├── audio_service.rs Same-user bounded Unix IPC, generation-owned streams and optional Rust mixing backend
│   ├── audio_realtime.rs Exclusive native FLOAT/ring sample steps, preallocated static DSP and explicit control handoff
│   ├── audio_stream.rs  Preallocated PCM rings, owned FLOAT frame-block pools and nonconsuming readiness
│   ├── audio_process.rs Shared significant-bit encoding, preallocated routes/gains and owned mixing progress
│   ├── audio_resample.rs Rational sinc conversion, explicit history transitions and numerical spectral admission
│   ├── audio_device.rs  Explicit native controls, descriptor-owned element locks, paired PCM/ELD observations and the caller control-node ABI seam
│   ├── audio_receiver.rs Bounded ELD parsing, jack availability, significant precision and receiver qualification
│   ├── audio_device_worker.rs Serialized native control queries/locks on one worker thread with owned futures
│   ├── audio_device/linux_uapi.rs Private Linux x86-64 control/discovery, native-or-node control dispatch, Unix credentials and kernel netlink ABI
│   ├── native_mixer.rs  Explicit gain and independent/shared/global mute bindings with guarded paired readbacks
│   ├── native_routes.rs Explicit enum recipes, paired reads/writes, labels/readbacks and shared event taint
│   ├── audio_channel_map.rs Native fixed/variable/paired TLV maps and preserved flags
│   ├── audio_pcm.rs     RW/flat mmap PCM, raw transfers, qualified DMA progress, signed nominal latency and the caller PCM-node ABI seam
│   ├── audio_pcm_worker/streaming.rs Finite interleaved/planar owned PCM and interrupt cancellation
│   ├── audio_pcm_worker/notified.rs Unique ring endpoints and wake-driven publication/capacity
│   ├── audio_pcm_worker/admission.rs Immediate worker-admission closure observers
│   ├── audio_pcm_worker/bridge.rs Interleaved/planar FLOAT and integer codecs, resampling and owned recovery
│   ├── audio_pcm_worker/mixer.rs Weak controls, finite/raw/notified repeated native mixes and recovery
│   ├── audio_pcm_worker.rs Bounded FIFO device worker, once-only futures and readiness-driven native transfers
│   ├── audio_session.rs Exact PCM setup, bound mixer/route attachments, sequential native writes and original errors
│   ├── audio_route_plan.rs Exact mode/map recipes, explicit target preparation and retained stage outcomes
│   ├── audio_route_executor.rs Actual ordered asynchronous route stages and owned recovery
│   ├── audio_pcm/linux_uapi.rs Private Linux x86-64 PCM ABI, ring mappings, synchronized pointer commits and native-or-node dispatch with padding-checked records
│   ├── xembed.rs        Bound plug/socket bodies, native ancestry queries and ordered embedding callbacks
│   ├── x11.rs           Safe wire requests, preserving size/close/input hints, ICC discovery and GPU imports
│   ├── x11/linux_uapi.rs Private Linux x86-64 ancillary descriptor-transfer ABI
│   ├── x11/composite.rs Manual native redirection, Damage repair and retained asynchronous retirement
│   ├── x11/input.rs     XI2 discovery, device classes/properties, pointer queries/warps and core-channel device grabs
│   ├── x11/cursor.rs    Shared ARGB/bitmap/glyph cursors, policy-qualified capabilities, owned animations, cursor leases and XFixes replacement
│   ├── x11/drag_grab.rs Scoped original-core drag grants, exact passive keys and mandatory retirement
│   ├── x11/error_trap.rs Nested native request/error intervals, checked barriers and retained asynchronous status
│   ├── x11/outputs.rs    RandR/ICC discovery, exact per-output policy, change tracking and renderer binding
│   ├── x11/xsettings.rs  Shared bounded native settings protocol, exact desktop names and owner-qualified snapshots
│   ├── x11/report.rs     Reported hint, window-control, focus, GPU-query and DRI3 requests with barrier evidence
│   ├── x11_selection.rs Typed text/URI/target reads, Label copy, Entry paste and MULTIPLE/INCR worker
│   ├── x11_selection/multiple.rs Requestor MULTIPLE preflight, correlation, children and retirement; owner serve reports
│   ├── x11_selection/typed.rs Decoded reads, UTF8/Label/Entry offers, Label copy claim and Entry paste futures
│   ├── x11_worker.rs    Owned native/ICC futures, FIFO job scheduling and mandatory destruction/unmap cleanup
│   ├── x11_window.rs    Window lifecycle, scaled defaults, advisory size/close/input hints and HeaderBar input
│   ├── x11_pixel.rs     Actual-visual TrueColor/ARGB tiles, safe byte encoding and native readback
│   ├── x11_output.rs    Raster/GPU output, tracked monitor ICC binding/rebinding, capacity waits and Present histories
│   ├── x11_input.rs     Native key/wheel/text routing, select-all stages and explicit focused clipboard actions
│   ├── x11_keyboard.rs  Bounded core keys/modifiers, Unicode actions and opt-in selection shortcuts
│   ├── pulse_audio.rs   Scoped mixer/application streams, guarded moves and bounded Unix event subscription
│   └── pulse_native.rs  Explicit cookie-authenticated native Unix framing, direct controls and copied PCM flow
├── vendor/harfrust/     Reviewed std-only Rust shaping, exact license and source provenance
├── tests/
│   ├── core.rs           Core integration-test entrypoint
│   ├── core/             Callbacks, async, allocation, adjustment and frame policies
│   ├── widgets.rs        Widget integration-test entrypoint
│   ├── widgets/          Widget state, input, Box layout and Windows dialog actions
│   ├── audio.rs          Audio integration-test entrypoint
│   ├── audio/            Virtual mixer, PCM transport and injected PulseAudio fixtures
│   ├── graphics.rs       Graphics integration-test entrypoint
│   └── graphics/         Pixel/color/scaling, renderer, Vulkan and safe tile policies
├── examples/
│   ├── custom_titlebar.rs Construction-only titlebar widgets and weak control requests
│   ├── custom_titlebar.ui Builder window content/titlebar and ordered side widgets
│   ├── async_response.rs  Executable console callback/future example
│   ├── notification_policy.rs Local suppressed submission and caller-owned preference JSON
│   ├── render_frame.rs    Actual headless rendering at 125% logical scale
│   ├── frame_benchmark.rs Release headless transfer latency workloads
│   ├── blend_benchmark.rs Release automatic ordered-blending completion timings
│   ├── sparse_benchmark.rs Release sparse ordered shader timings and output checksum
│   └── paced_frames.rs   Synthetic deadlines connected to real headless rendering
├── reference/
│   ├── ARCHITECTURE.md.original.txt   Unmodified borrowed document
│   ├── STYLE_GUIDE.md.original.txt    Unmodified borrowed document
│   ├── gesture-artwork-provenance.json Pinned upstream artwork URLs and hashes
│   └── provenance.json               Source locations and integrity hashes
├── tools/               Review merge, test verification and report regeneration
│   ├── merge_contract_reviews.py Explicit existing-row decisions and finite source hashes
│   ├── verify_contracts.py Xvfb test runs mapped to contract checks and catalog evidence
│   ├── xfce_behavior_matrix.py Frozen-source validation and the Hexface HTML behavior matrices
│   └── refresh_progress.py Current matrices, source identity and verified-check counts
├── reports/
│   ├── behavior_catalog.json         Generated upstream inventory plus enhancements
│   ├── xfce-rust-behavior-matrix.json Hexface contracts, source evidence and implementation-only scoring
│   ├── xfce-rust-behavior-matrix.html Searchable Hexface matrices and scoped validation records
│   ├── test_contracts.json           Explicit test-to-acceptance mappings
│   ├── test_suite_inventory.json     Retained fixtures, consolidation and historical evidence
│   ├── test_results.json             Source fingerprints and actual execution evidence
│   ├── verified_summary.json         Verified-check counts for the current source fingerprint
│   ├── implementation_snapshot.json  Current source-only counts and untested fingerprint
│   ├── dependency_audit.json         Rust dependencies and source/build hashes
│   ├── performance.json              Fingerprinted transfer measurements and limits
│   ├── blend_performance.json        CPU/shader blend timings and precision context
│   ├── sparse_performance.json       Flat/tiled shader samples and output agreement
│   ├── audio-driver-design.html      Dedicated direct-device architecture proposal
│   ├── audio-driver-contracts.json   29 implementation contracts and 90 paused checks including hardware qualification
│   ├── gdk-platform-contracts.json   Reviewed status and native limits for the requested eight GDK scopes
│   ├── runs/                         Execution logs grouped by source fingerprint
│   └── progress.html                 Generated implementation/testing matrices
├── hex-toolkit-report.html           Generated workspace report with reports-relative data links
└── target/                           Generated build outputs, excluded from source packages

Workspace report generation: tools/refresh_progress.py reads source metadata, review
decisions and the verified-check summary. Testing credit comes only from
tools/verify_contracts.py, which runs cargo test on a private Xvfb display with a scratch
HOME and maps passing tests to checks through reports/test_contracts.json.
tools/merge_contract_reviews.py applies only explicitly reviewed existing catalog rows
whose declared source dependencies still match their recorded fingerprints.
```

## Hexface installed development SDK boundary

The desktop application package is `apps/hexface`, separate from the toolkit package. Its Cargo
directory source is `/usr/share/hextk/rust-vendor` supplied by `libhextk-dev 0.5.0-1`;
`tools/build_hexface.py` checks dependency provenance before an offline build. Shared desktop
application modules import the application facade, which reexports the installed SDK and owns
new Xfconf/settings/panel services, installation locking, scale-bridge publication and branding.
Root desktop binary targets are forwarding launchers, with no UI implementation. Toolkit
source changes are not implicitly incorporated into Hexface: a new SDK package must be installed
to change toolkit behavior.

Panel, desktop and notification roles have separate lifetime ownership. The default coordinator
retains desktop/notifications and starts a panel child. Panel restart uses exec after releasing
its resources; plain panel termination leaves the coordinator alive. Native clock/separator
extensions are child processes behind a versioned bounded JSON stream, timed by a worker.
Generations retire stale views; malformed/stalled children are killed and reaped, with three
bounded restarts. The parent owns all native widgets. Legacy GTK/GObject plugin ABI is excluded.

## Application WM contracts

The Hexface manager owns screen WM selection/announcement/conversion and save-set lifecycle,
separate mapping/stacking publications, filtered EWMH states and per-client allowed actions.
`tools/hexface_wm_protocols.py` checks the downloaded supported-atom inventory against native
capability declarations; unavailable synchronization/startup and opaque-region optimization hints remain unadvertised.
The shared typed `wm_preferences` model reads the existing `xfwm4` channel. It supplies decoration
layout and title actions plus click/sloppy focus, independent raise delays and serial-time activation
policy. Actual nonzero server timestamps support ICCCM input models and selection conversion.
Owned core button grabs and replay live on a separate authenticated `focus_clicks` wire connection;
structured wire errors distinguish harmless disappeared resources from transport failure. Disconnection
releases these grants and a bounded retry observes current clients again. Frames and root redirection
remain on the primary installed-SDK connection. Cleanup preserves a superseding owner's identity.

`window_decoration` owns bounded theme discovery and decoded PNG/XPM parts over installed SDK image,
text and surface primitives. The same validated control geometry drives painting, hit testing and
picker anchors. Release commits/cancellation, pressed/hover feedback and native window-menu actions
stay in application WM policy. `window_magnetism` owns deterministic outer-frame attraction and
resistance separately from tiling; current visibility/layers, reserving panels and size hints bound
its native drag integration, including detached snap/maximize release. Full theme metrics/palette,
synchronized resize and physical hardware certification remain separate.
`window_groups` resolves bounded parent/group snapshots, detaches cycles and caches ancestry.
A stable topological stack inherits ancestor layers; raise/lower moves families, and active
fullscreen families rise above docks. Relationships also drive modal focus, initial dialog
placement, workspace/minimize inheritance and safe detachment when a parent disappears.
`window_geometry` owns explicit ICCCM gravity and strict installed-SDK legal-size fitting.
Keyboard move/resize, pointer edges and Alt/Control/Super modifier drags use the same SDK leases,
constraint solver, snapshot cancellation and release paths. The click adapter thaws and releases
its synchronous pointer grab before handing a modifier gesture to the primary SDK connection.
Absent legacy gravity retains native content-origin positioning; explicit gravities cover all
ten anchors. Alt+F7/F8, native menu actions and EWMH keyboard directions enter the same controller.
`window_placement` owns ratio-selected center/mouse placement and deterministic smart overlap
minimization, with at most 128 sampled edge candidates per axis and all visible obstacles scored.
Physical workareas retain legal oversized dimensions and a reachable frame grip. Explicit client
positions, adopted windows and dialog relationships bypass automatic placement. Absent legacy
placement preferences preserve native positioning; configured placement selects the pointer output.
Fullscreen monitor requests use the installed SDK's native Xinerama ordering, with validated spans,
invalid-index reset and topology invalidation. Fullscreen exit selects the floating restore output
before reinstating per-axis maximize/snap state. Panel reservations affect maximization, not fullscreen.
`wm_actions` validates the WM-only Xfconf catalog and shared Motif/role/geometry capabilities.
Menus, title controls, keyboard dispatch and EWMH state requests use the same supported actions.
Urgency is acknowledged on activation without overwriting client-owned WM_HINTS; explicit attention
and new urgency transitions remain independent and draw a theme-independent title indicator.
`shortcut_bindings` projects semantic modifier roles, shifted symbols and lock variants for both
WM and application commands. WM reconciliation retains exact existing tuples, acquires complete
variant groups and rolls back only fresh grants after a conflict. Native diagnostic epochs identify
completed reconciliations. Interactive cancel/direction bindings do not capture bare application keys.
`window_cycle` resolves current-workspace/hidden/skip/modal filters, application grouping and
MRU/stack/creation order. Its native controller leases both input channels, draws a density-aware
scrolling switcher and optional frame outline/readback preview, and changes focus/visibility only on
commit. Cancellation restores surviving stack order; changing maps/configuration retires the lease.
Readback previews are bounded and explicitly unavailable for occluded, hidden or oversized targets;
full composited thumbnails remain with the compositor contracts. Menu viewports keep every desktop
action reachable at high DPI, and map-change dismissal restores focus with a fresh server timestamp.
No installed SDK source or root toolkit implementation is changed by these application contracts.

## Native desktop compositor

`apps/hexface/src/compositor.rs` owns typed xfwm4 compositor/effect settings and a worker tied to
this WM's supporting-window identity. Absence of `use_compositing` preserves existing ownership;
explicit true selects the native implementation. A foreign compositor is refused. The installed
SDK still owns authentication, keyboard/output discovery and public platform types. An exclusive
`compositor/native.rs` connection supplies missing Composite/Damage/Render requests through the
shared bounded `native_wire` framing, with no C/GTK/GLX binding or new dependency.

The native owner atomically claims `_NET_WM_CM_Sn`, announces a server timestamp, redirects root
children, acquires the Composite overlay and makes its input region empty. Named window pixmaps,
visual-qualified Render pictures, Damage objects and separately redirected ARGB child content
have explicit lifetimes. Ordinary managed child content shares the redirected frame backing;
frame and client clips receive independent opacity. Bounding shapes clip actual physical drawing,
and override windows participate in root stacking. Damage coalesces into conservative full-scene
repaints, with an offscreen scene and presentation buffer. Root wallpapers use validated pixmap
geometry. Scene/window/shape/request bounds fail closed into ordinary uncomposited X11 output.
Server redirection transitions use the standard client Expose/redraw contract.

Percentage settings cover frame, inactive, move, resize and popup opacity; the WM publishes its
current interaction owner separately from the compositor connection. Native opacity and lock hints
stay client-owned. Layered soft shadows follow per-output exact scale, including live changes.
Desktop zoom uses a checked fixed transform and optional pointer following, with exact modifier/lock
wheel grabs; conflicts roll back fresh grants and ordinary wheel events remain available. The native
hardware cursor stays at physical size. Fully opaque root-covering fullscreen/bypass clients may use
ordinary X11 output; shaped, translucent, zoomed or covered scenes resume composition. Hint value 2
prevents bypass. Restoring composition reacquires current pixmaps instead of reusing stale backing.

`auto` chooses native Present when available; `xpresent` uses its real Complete/Idle notifications,
with no presentation-buffer writes before Idle. `off` copies a completed offscreen scene and makes
no vblank claim. Missing Present and requested GLX have explicit copy fallback; a 750ms Idle deadline
retires the context before the worker retries in copy mode. Selection loss, transport/render failure,
disable and process exit release native resources through the exclusive connection. Diagnostic
status includes owner/output identities, scene/resource/damage/frame counts, zoom, mode, completion
count and fallback flags. Cleanup checks its own status marker and never clears a foreign selection.
Hardware timing, GPU/GLX backends, exact upstream shadow kernels, enlarged cursor sprites and unified
per-output ICC transformations remain separate; server-encoded XRender blending is explicit.

## Native workspace policy

`apps/hexface/src/workspaces.rs` owns the typed count/name history, revisioned D-Bus editor
protocol, per-display/screen lease, Xfconf reconciliation and checked public X11 publication.
A read-only bootstrap snapshot preserves legacy settings before SDK default publication, and
commits only after WM ownership succeeds. The application WM policy supplies selection/count/client placement over installed SDK primitives; an application worker repairs
relocated client desktop properties and publishes UTF-8 names. The native workspace editor
uses the same typed service, with all blocking calls off the UI thread. Native intent is one
Xfconf property in `hexface-workspaces`; the `xfwm4` count/names remain compatibility mirrors
and accept legacy settings edits. Pending intent survives acknowledgement failure. Mirrors,
root/client properties and saved intent are not a distributed atomic transaction. A settings-record
lease prevents competing native writers on other displays sharing the same session bus.

The retained settings daemon's workspace observer cannot be unloaded independently. It may
observe the legacy mirror but is not required by the native policy. Source equality prevents
feedback writes; WM identity and per-display service ownership fence native writers. Malformed
or stale state is rejected, inactive names are retained across native count changes, and sticky
clients retain their all-workspaces identity. W10 adds revision-fenced Insert/Delete and layout/cycle
navigation. The WM relocates selection and all non-sticky desktops in one event before acknowledging
count; the service publishes names and clears its durable pending descriptor. An uncached root
receipt survives WM replacement so an acknowledged edit cannot shift clients twice after a crash.
Startup seeds the correct count before adopting surviving clients. Normal count edits retain name
history; indexed deletion removes that name. Topology requests use a checked 32-bit operation serial
within the existing 64-bit settings revision and refuse serial exhaustion before saving intent.
EWMH orientation, corner and incomplete layout cells drive navigation; live wrap_layout/wrap_cycle
settings independently govern grid and sequential movement. Ctrl+Alt+arrows share current native
modifier-role/grab ownership with the WM shortcuts. The editor exposes Insert/Delete and requires
unsaved count/name edits to be applied or reloaded before a topology action.


## Panel registry and native settings views

`apps/hexface/src/panel_plugins.rs` owns the bounded compiled catalog, versioned instance
registry, clock preferences and separator preferences. Persistent IDs are distinct from child
process generations. `apps/xfce_session/plugins.rs` reconciles that registry with per-output
providers and edits current disk observations before saving. Only acknowledged settings supply
visible plugin content. The parent owns widgets, expansion and logical sizing; children supply
bounded clock/separator state through the native process protocol. Full panel layout and legacy
binary-plugin compatibility are outside this registry.

`settings_editor.rs` owns typed Xfconf observations, persistable forms and conflict/lock checks;
`device_policy.rs` owns read-only XI2 inventory and explicit mutation availability. Their native
views live in `apps/xfce_session/device_settings.rs`, with blocking transport on workers.
Configuration reset failures preserve the backend cause and freshly observed state because
Xfconf may mutate before returning an error. The editor cannot provide atomic compare-and-swap.
Unsupported persistence types remain inspect/reset-only. Device IDs are ephemeral, identity can
be ambiguous, and physical policy remains retained under the existing ownership group.
Standalone native dialogs pump the installed runtime through its public bounded display-sync
API while application lifecycle stays on the session loop. Input summaries use fixed lines to
avoid repeated wrapped-label layout in the installed SDK; no SDK sources are modified.


## Settings catalog and display transactions

`apps/hexface/src/settings_catalog.rs` reuses the bounded XDG application catalog for localized
settings discovery, category/search filtering and fresh standalone launch validation. Its native
view is `apps/xfce_session/settings_dashboard.rs`; legacy plug/socket ABI is not implemented.
`display_modes.rs` plans coherent mode/rotation/reflection/CRTC/primary layouts from advertised
capabilities. Its `wire.rs` adapter uses installed SDK authentication/setup, then exclusively owns
the bounded RandR connection because that SDK exposes no modeset method. `display_transaction.rs`
owns the per-screen lease, independent ten-second guardian and server-qualified recovery journal.
`apps/xfce_session/display_settings.rs` presents worker snapshots and confirmation controls using
installed SDK widgets and exact scale metadata. No installed toolkit sources are patched.
`display_profiles.rs` owns strict private saved identities, portable mode specifications and
unambiguous matching. `display_policy.rs` owns debounce, new-output and internal lid intent, typed
UPower/logind observations and the explicit native service. `settings_publication.rs` uses installed
SDK tokens for per-screen XSETTINGS managers, serials and owned-resource merging. The service
reserves both settings bus names before mutation and refuses existing owners. The default session
keeps retained input helpers; starting the native service requires a separate explicit handoff.

## Appearance, external toolkit and core keyboard policy

`appearance_policy.rs` validates SDK font/assets and strict private theme/rendering overrides;
`apps/xfce_session/appearance_settings.rs` owns native selection/reset controls. SDK Settings
bindings consume those overrides, while typed Xfconf edits preflight locks and types and retain
unselected keys. Canonical font/cursor policy stays separate from rendering extras and global
compatibility scale is preserved. Default/reset removes the owning application origin.
`gtk_propagation.rs` owns decoration translation and acknowledged two-way scalar GSettings
synchronization. The optional installed gsettings endpoint configures external consumers; it is
not a linked GTK implementation. Source-change detection and equality suppress feedback.
`keyboard_policy.rs` owns validated XKB repeat controls, modifier-derived one-time NumLock
restoration and observed-state persistence. `native_wire.rs` centralizes SDK-authenticated setup,
bounded exclusive framing, serials and deadlines shared with the RandR adapter. Failed wire
requests close their stream, releasing server grabs. None of these modules patch the installed
SDK. Native input and settings access policy is described below.

## Layout, application accelerator and pointer policy

`apps/hexface/src/keyboard_layout.rs` owns opt-in typed evdev policy and compile-before-load XKB
transactions through installed X.Org endpoints. Per-master/slave rollback maps, published rules
metadata and fresh mapping/topology observations prevent stale slave maps and silent invalid
variants. `platform_command.rs` centralizes bounded endpoint execution with private output files,
deadlines and child reaping for both XKB and external GSettings configuration.

`application_shortcuts.rs` uses installed accelerator, keymap, exact passive-grab and event APIs.
It derives virtual/lock modifiers from observed maps, refuses ambiguous or conflicting command
grants, and retires only successful owned tuples. A dedicated worker separates dispatch from
modeset waits; literal argv, rate limits and a bounded reaped child pool define launch semantics.
Map notifications refresh both application and existing WM snap bindings.

`pointer_policy.rs` owns per-device profiles; `pointer_policy/wire.rs` supplies guarded XI2 property
and XI1 button/feedback/mode setters absent from the SDK. Fresh identity checks and bounded server
grabs protect ID reuse; complete property type/size validation precedes writes and readback checks
acceptance. Unsupported properties remain explicit. In-process baselines restore only unchanged
owned values. `pointer_policy/typing.rs` handles legacy Synaptics suppression in an independent Rust
process, with raw-key idle timing, parent EOF cleanup and device-local crash recovery markers.
Libinput retains driver-managed typing suppression. All of these are application policy over the
installed development package; no installed SDK source, GTK binding or C helper is modified.


## Accessibility, association editing and settings navigation

`keyboard_accessibility.rs` reuses the SDK-authenticated keyboard control connection and applies
masked AccessX policy with actual readback. It preserves independent repeat/layout/lock controls,
converts mouse units, observes gesture/timeout changes without continuous override and supplies
optional SDK notification feedback. Native editor publication preflights owned values and Xfconf
locks; stale or partially failed multi-key writes require explicit reload.

`default_applications.rs` delegates MIME lookup and launches to the installed registry. Application
policy validates fresh entries and edits only selected user association keys, including advanced
user defaults and reset of legacy user overrides. Bounded parsing preserves unrelated/future data;
cooperative file leases, fresh observations and private atomic replacements guard writes. A failed
multi-file publication attempts comparison-based restoration and reports uncertainty. No retained
helper executable or GTK binding is used for these native association paths.

`apps/xfce_session/settings_access.rs` is shared with the standalone scale utility. Preparation
adds keyboard help/Close before mapping; navigation and accessibility inspection start after mapping.
Logical traversal skips unavailable/hidden controls, reveals targets through SDK adjustments and
defers focus updates out of input callbacks. Dialog bounds are constrained by exact per-output
scale as well as reported workarea. Accessible labels preserve explicit names, contextual relations
and Unicode metadata. Application-only dependency optimization keeps Rust SDK text shaping usable
in development builds without changing installed code or the toolkit workspace.


## Panel placement and sizing policy

`src/desktop_panel/layout.rs` is application-owned policy shared by the panel record and UI.
It resolves persistent binding/edge/mode/position, contiguous same-density spanning, drag locks,
logical row dimensions, bounded content length and icon size into checked physical geometry.
`PanelItems` version 4 embeds placement and visibility preferences while preserving versions 1–3 on import.
Disconnected bindings retain their identity and record; a surface exists only while its target
is available. Native provider IDs stay with the panel's home key when its output changes.

The native grid redistributes existing sections across rows or columns without destroying
focused widgets. Measurement drives automatic length; the output bounds cap the native owner
viewport and scrolling exposes overflow. Complete item ordering and packing use the composition
sidecar described below.
All geometry and property operations use installed-SDK APIs. General edge reservations now
use the application protocol described below; legacy top reservations and outer-root EWMH struts
remain compatibility paths. No SDK patch or legacy UI is linked.


## Autohide and arbitrary-edge reservations

`desktop_panel/visibility.rs` owns validated visibility preferences, explicit monotonic deadlines
and generation-scoped freeze tokens. Each native surface owns its controller and reveal window;
there are no detached hide callbacks. Geometry/settings replacement invalidates old generations.
Separate menu, native-grab and drag leases prevent premature thaw. Active frame geometry and
pointer state come from bounded installed-SDK worker queries. Unknown pointer state fails open.
Autohide overlays usable space even while visible; fixed panels can disable reservation explicitly.

`desktop_panel/reservation.rs` defines one bounded six-word native property and canonical empty
record. A mapped dock's property is authoritative: malformed records release native reservation
and do not resurrect stale legacy struts. Absent native records retain legacy top/EWMH support.
The WM derives per-output workareas and client placement together; no policy worker races its
root properties. Global EWMH rectangles remain distinct from per-output workareas at internal edges.

The installed SDK WM lacks an injection hook for non-top reservations. Hexface therefore owns
an adapted Rust policy and its keyboard/picker/preview helpers under `apps/hexface/src/desktop_wm`.
`reports/hexface-wm-policy-baseline.json` pins all four original SDK source hashes. The policy
uses public installed-SDK X11, surface/text, exact-scale and snapping APIs. Its private SDK font-DPI
constant is an application baseline constant; no private API access or SDK file edits are required.
The branding/workspace wrapper retains its ownership and lifetime rules. Inherited WM regression
fixtures now execute this application policy through the installed-SDK package boundary.


## Panel appearance and composition sidecar

`apps/hexface/src/panel_customization.rs` owns the bounded schema-3 sidecar: per-panel appearance,
stable launcher identities, full item order, row packing, locks and checked cross-panel membership.
`apps/xfce_session/customization.rs` owns native grids, scoped CSS providers, compositor ownership
observations and physical drag markers. Existing boxes stage new launcher/provider objects before
capture; controls retain their identity within a panel. Native base size requests survive overrides,
and stale or unavailable provider views retire instead of leaving a prior generation visible.
Provider and launcher record reorders update their existing sidecar slots, preserving full-bar
interleaving, per-item packing and stable identities. Dragged providers mirror order back to their
registry so both native control paths agree.

Rows/mode changes invalidate placement independently of item changes. Markers are override-redirect
Tooltip windows excluded from task/pager lists and focus. Native menu/grab/drag ownership remains
compatible with P03; customization updates precede the final visibility/reservation step. Appearance
falls back to opaque without a compositor and to configured color without a usable PNG.

Cross-file moves serialize/validate candidates before publication, compare observed records and
track attempted writes. Selective returned-error rollback preserves intervening edits and reports
uncertain conflicts. It does not provide crash atomicity or filesystem compare-and-swap. The policy
and UI continue to use only the installed SDK's public APIs, with no new dependencies or SDK edits.

## Reviewed panel profiles and current task intents

`apps/hexface/src/panel_profiles.rs` owns bounded Xfconf XML/native bundle parsing, explicit mapping,
unsupported-source retention, preview snapshots and exact input/replaced-record archives. The XML
subset accepts nested Xfconf properties and typed arrays without DTD/entity resolution. Native
record loaders validate/migrate supported schemas, and their save paths back up older input first.
`panel_customization::publish_records` shares optimistic checked publication and selective rollback
between item moves and four-record profile replacement. Native preferences expose preview/apply
and create-new export through `apps/xfce_session/profiles.rs`; assets remain external references.
The owned profile-editor process has its own installed-SDK runtime and bounded diagnostic status.
Its caller retains the hidden preferences draft and restores it after reaping the editor. Panel
refresh drains native events and accepts superseded monitor observations while the display remains
open, rather than abandoning all native updates for a newer monitor generation.

`native_plugins` transports typed event values through the installed D-Bus codec inside a bounded
hex envelope. Child echoes verify decoding; request sequence, provider generation and expiry fence
acknowledgements and queued effects. The panel fans out under one deadline without a live registry
borrow during waits. `panel_tasks` resolves primary/explicit actions from a fresh installed-SDK EWMH
snapshot. `panel_tasks` also owns deterministic grouping/filtering/five sort policies, overflow
packing, wheel boundaries and generation-fenced drag dwell. `apps/xfce_session/tasks.rs` observes
bounded WM_CLASS/urgency metadata and physical monitor intersections through public SDK workers;
per-surface task views own native menus, serialized wheel input and weak XDND contexts. Callbacks
revalidate current eligibility before actions or manual-order writes. Menus defer widget replacement
and suspend cycling/dwell. Logical overflow packing reserves its menu control and shares P02
viewports. Composition versions 1–2 migrate to 3 with exact backups and defaults for added preferences;
profile exports carry the new settings without introducing another sidecar or native dependency.


## Panel workspace navigation and desktop visibility

`apps/hexface/src/panel_navigation.rs` owns validated composition preferences, pager cell ordering,
clipped physical-to-logical thumbnail projection, scroll endpoints and monotonic hover ownership.
`apps/xfce_session/navigation.rs` renders native grids/buttons and schematic window miniatures,
serializes wheel actions, revalidates workspace selection and observes external Show Desktop state.
It reuses task frame observations and public installed-SDK drawing/X11 APIs. Show Desktop adopts
explicit ownership on primary press, and physical pointer observations control hover retirement;
native grab-induced Leave crossings cannot invert the subsequent click. Composition schema 3
backs up versions 1–2 exactly; the existing profile bundle transports all preferences.

The application WM tracks show-desktop hiding independently of ordinary minimization, preserving
restore membership across workspace changes. Explicit activation/new clients cancel that set into
ordinary minimized state, and normal exit restores only surviving eligible clients and focus.
EWMH shading collapses only the decorated frame; client geometry and normal/snap restore records
remain intact. Plain middle-click on Show Desktop owns shade dispatch; Ctrl+middle-drag retains
composition movement. Pending temporary hover effects are cancelled when a surface retires.


The installed Grid class supplies layout/map without child draw chaining. The application's
`paint_panel_grid` adapter paints clipped windowless children sharing the current drawable, using
public WidgetDrawContext/WidgetState APIs. Native-window children retain their own expose path.
Both composition and pager grids install this adapter; a private 200% framebuffer check verifies
the resulting miniature pixels. Miniatures use managed sRGB Image surfaces and repaint only when
scene, workspace, layout or settings change; unchanged captions/tooltips are retained.
