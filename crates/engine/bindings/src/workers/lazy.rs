//! Preludes loaded on first use.
//!
//! Compiling a prelude costs about 2 ms per 1 000 lines and about 1 MiB of
//! memory per realm, so preludes that most realms never use are installed
//! as *stubs*: their globals (and a few prototype members) become accessor
//! properties whose native getter and setter run the prelude in that realm,
//! remove the stubs and then answer as the prelude would have. The stubs
//! are native functions (no script is compiled until the prelude is
//! needed). The getters are marked as those of properties defined on first
//! use (`NativeSpecial::LazyProperty`), so property descriptors are the
//! prelude's: `Object.getOwnPropertyDescriptor` (and redefinitions) load
//! the prelude first. Used for the workers prelude in window realms (most pages never
//! create a worker, a message channel or a service worker), the crypto
//! prelude in window realms, the storage
//! prelude in window realms (loaded as well when a storage event arrives,
//! see `storage::pump`) and for the compatibility and storage preludes in
//! worker realms (see [`super::scope`]).

use oxide_js::vm::object::{NativeSpecial, ObjectKind};
use oxide_js::vm::{CallCtx, JsResult, ObjRef, PropertyKey, Value, Vm};

use crate::rt::attrs;

/// A lazily loaded prelude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lazy {
    /// `workers.js` (window realms).
    Workers,
    /// `compat.js` (worker realms).
    Compat,
    /// `storage.js` (worker realms).
    Storage,
    /// `storage.js` (window realms: also Web Storage and the quota API).
    WindowStorage,
    /// `crypto.js` (window realms).
    Crypto,
    /// `canvas.js` (window and worker realms).
    Canvas,
    /// `websocket.js` (window and worker realms).
    WebSocket,
    /// `webaudio.js` (window realms).
    WebAudio,
    /// `webrtc.js` (window realms).
    WebRtc,
    /// `eventsource.js` (window and worker realms).
    EventSource,
    /// `reporting.js` (window and worker realms).
    Reporting,
    /// `trusted_types.js` (window and worker realms).
    TrustedTypes,
    /// `capture.js` (window realms; loads the WebRTC and canvas preludes
    /// first).
    Capture,
    /// `fs.js` (window realms: also the File System Access pickers).
    Fs,
    /// `fs.js` (worker realms: also `FileSystemSyncAccessHandle` in
    /// dedicated workers).
    WorkerFs,
    /// `credentials.js` (window realms, secure contexts).
    Credentials,
    /// `webcodecs.js` (window and dedicated worker realms).
    WebCodecs,
    /// `svg.js` (window realms; installed by the compatibility prelude, see
    /// `Lazy::in_place`).
    Svg,
    /// `animations.js` (window realms).
    Animations,
    /// `typedom.js` (window realms).
    TypedOm,
    /// `speech.js` (window realms, where the embedder can speak).
    Speech,
    /// `desktop.js` (window realms, secure contexts, where the embedder
    /// can).
    Desktop,
    /// `observable.js` (window and worker realms).
    Observable,
    /// `geometry.js` (window and worker realms).
    Geometry,
    /// `xpath.js` (window realms).
    XPath,
    /// `aria.js` (window realms).
    Aria,
}

impl Lazy {
    fn name(self) -> &'static str {
        match self {
            Lazy::Workers => "workers",
            Lazy::Compat => "compat",
            Lazy::Storage => "storage",
            Lazy::WindowStorage => "windowstorage",
            Lazy::Crypto => "crypto",
            Lazy::Canvas => "canvas",
            Lazy::WebSocket => "websocket",
            Lazy::WebAudio => "webaudio",
            Lazy::WebRtc => "webrtc",
            Lazy::EventSource => "eventsource",
            Lazy::Reporting => "reporting",
            Lazy::TrustedTypes => "trustedtypes",
            Lazy::Capture => "capture",
            Lazy::WebCodecs => "webcodecs",
            Lazy::Svg => "svg",
            Lazy::Fs => "fs",
            Lazy::WorkerFs => "workerfs",
            Lazy::Credentials => "credentials",
            Lazy::Animations => "animations",
            Lazy::TypedOm => "typedom",
            Lazy::Speech => "speech",
            Lazy::Desktop => "desktop",
            Lazy::Observable => "observable",
            Lazy::Geometry => "geometry",
            Lazy::XPath => "xpath",
            Lazy::Aria => "aria",
        }
    }

    /// The prelude defines its properties over its stubs (which stay in
    /// place while it runs, as plain accessors), so the order of the
    /// properties is the one of a prelude run at start-up; it defines
    /// nothing where no stub of its own is (`N.isStub`). Its globals are
    /// stubbed only where missing, its members are enumerable (as it
    /// defines them) and take assignments (loading first).
    fn in_place(self) -> bool {
        matches!(self, Lazy::Svg | Lazy::Aria)
    }

    fn from_name(s: &str) -> Option<Lazy> {
        Some(match s {
            "workers" => Lazy::Workers,
            "compat" => Lazy::Compat,
            "storage" => Lazy::Storage,
            "windowstorage" => Lazy::WindowStorage,
            "crypto" => Lazy::Crypto,
            "canvas" => Lazy::Canvas,
            "websocket" => Lazy::WebSocket,
            "webaudio" => Lazy::WebAudio,
            "webrtc" => Lazy::WebRtc,
            "eventsource" => Lazy::EventSource,
            "reporting" => Lazy::Reporting,
            "trustedtypes" => Lazy::TrustedTypes,
            "capture" => Lazy::Capture,
            "webcodecs" => Lazy::WebCodecs,
            "svg" => Lazy::Svg,
            "fs" => Lazy::Fs,
            "workerfs" => Lazy::WorkerFs,
            "credentials" => Lazy::Credentials,
            "animations" => Lazy::Animations,
            "typedom" => Lazy::TypedOm,
            "speech" => Lazy::Speech,
            "desktop" => Lazy::Desktop,
            "observable" => Lazy::Observable,
            "geometry" => Lazy::Geometry,
            "xpath" => Lazy::XPath,
            "aria" => Lazy::Aria,
            _ => return None,
        })
    }

    /// The globals the prelude defines (that realms of this kind keep).
    fn globals(self) -> &'static [&'static str] {
        match self {
            Lazy::Workers => super::WINDOW_GLOBALS,
            Lazy::Compat => super::scope::COMPAT_GLOBALS,
            Lazy::Storage => super::scope::STORAGE_GLOBALS,
            Lazy::WindowStorage => WINDOW_STORAGE_GLOBALS,
            Lazy::Crypto => &[
                "crypto",
                "Crypto",
                "SubtleCrypto",
                "CryptoKey",
                "QuotaExceededError",
                // The structured-clone hook of `CryptoKey` (read by the
                // clone code of frames.js, workers.js and storage.js).
                "__rustomiumCryptoClone",
            ],
            Lazy::Canvas => CANVAS_GLOBALS,
            Lazy::WebSocket => &["WebSocket", "CloseEvent"],
            Lazy::WebAudio => crate::webaudio::GLOBALS,
            Lazy::WebRtc => crate::webrtc::GLOBALS,
            Lazy::EventSource => &["EventSource"],
            Lazy::Reporting => &["ReportingObserver"],
            Lazy::TrustedTypes => crate::trusted_types::GLOBALS,
            Lazy::Capture => crate::capture::GLOBALS,
            Lazy::WebCodecs => crate::webcodecs::GLOBALS,
            Lazy::Svg => SVG_GLOBALS,
            Lazy::Fs => crate::fs::WINDOW_GLOBALS,
            Lazy::WorkerFs => crate::fs::WORKER_GLOBALS,
            Lazy::Credentials => crate::credentials::GLOBALS,
            Lazy::Animations => crate::animations::GLOBALS,
            Lazy::TypedOm => crate::typedom::GLOBALS,
            Lazy::Speech => crate::speech::GLOBALS,
            Lazy::Desktop => crate::desktop::GLOBALS,
            Lazy::Observable => &["Subscriber", "Observable"],
            Lazy::Geometry => crate::geometry::GLOBALS,
            Lazy::XPath => crate::xpath::GLOBALS,
            Lazy::Aria => &[],
        }
    }

    /// Members of interfaces it defines.
    fn members(self) -> &'static [Member] {
        match self {
            Lazy::Workers => WORKERS_MEMBERS,
            Lazy::Compat => COMPAT_MEMBERS,
            Lazy::Storage => STORAGE_MEMBERS,
            Lazy::WindowStorage => WINDOW_STORAGE_MEMBERS,
            Lazy::Crypto => &[],
            Lazy::Canvas => CANVAS_MEMBERS,
            Lazy::WebSocket => &[],
            Lazy::WebAudio => &[],
            Lazy::WebRtc => &[],
            Lazy::EventSource => &[],
            Lazy::Reporting | Lazy::TrustedTypes => &[],
            Lazy::Capture => CAPTURE_MEMBERS,
            Lazy::WebCodecs => &[],
            Lazy::Svg => SVG_MEMBERS,
            Lazy::Fs => FS_MEMBERS,
            Lazy::WorkerFs => &[],
            Lazy::Credentials => CREDENTIALS_MEMBERS,
            Lazy::Animations => ANIMATIONS_MEMBERS,
            Lazy::TypedOm => TYPED_OM_MEMBERS,
            Lazy::Speech | Lazy::Desktop | Lazy::Geometry => &[],
            Lazy::Observable => OBSERVABLE_MEMBERS,
            Lazy::XPath => XPATH_MEMBERS,
            Lazy::Aria => ARIA_MEMBERS,
        }
    }

    fn run(self, vm: &mut Vm) {
        match self {
            Lazy::Workers => super::install_full_prelude(vm),
            Lazy::Compat => {
                crate::compat::install_compat_prelude(vm);
                // The streams prelude adds `Blob.prototype.stream()` when
                // `Blob` exists at start-up, which a lazy `Blob` did not.
                let realm = vm.realm;
                let _ = vm.eval_script_in(
                    "(() => { const B = globalThis.Blob; if (typeof B === 'function' && typeof B.prototype.stream !== 'function' && typeof globalThis.Response === 'function') Object.defineProperty(B.prototype, 'stream', { value: function stream() { return new Response(this).body; }, writable: true, configurable: true, enumerable: true }); })()",
                    realm,
                );
            }
            Lazy::Storage | Lazy::WindowStorage => crate::storage::install_storage_prelude(vm),
            Lazy::Crypto => {
                crate::crypto::install_crypto_prelude(vm);
                // Loaded after the document's URL was known: drop the
                // `[SecureContext]` members now.
                let realm = vm.realm;
                crate::crypto::apply_secure_context(vm, realm);
            }
            Lazy::Canvas => crate::canvas::install_canvas_prelude(vm),
            Lazy::WebSocket => crate::websocket::install_websocket_prelude(vm),
            Lazy::WebAudio => crate::webaudio::install_webaudio_prelude(vm),
            Lazy::WebRtc => crate::webrtc::install_webrtc_prelude(vm),
            Lazy::EventSource => crate::eventsource::install_eventsource_prelude(vm),
            Lazy::Reporting => crate::reporting::install_reporting_prelude(vm),
            Lazy::TrustedTypes => crate::trusted_types::install_trusted_types_prelude(vm),
            Lazy::Capture => {
                // Its tracks are WebRTC's; canvas capture reads 2D contexts.
                load(vm, Lazy::WebRtc);
                load(vm, Lazy::Canvas);
                crate::capture::install_capture_prelude(vm);
            }
            Lazy::Fs | Lazy::WorkerFs => crate::fs::install_fs_prelude(vm),
            Lazy::Credentials => crate::credentials::install_credentials_prelude(vm),
            Lazy::Animations => crate::animations::install_animations_prelude(vm),
            Lazy::TypedOm => crate::typedom::install_typedom_prelude(vm),
            Lazy::Speech => crate::speech::install_speech_prelude(vm),
            Lazy::Desktop => crate::desktop::install_desktop_prelude(vm),
            Lazy::Observable => crate::observable::install_observable_prelude(vm),
            Lazy::Geometry => crate::geometry::install_geometry_prelude(vm),
            Lazy::XPath => crate::xpath::install_xpath_prelude(vm),
            Lazy::Aria => crate::aria::install_aria_prelude(vm),
            Lazy::WebCodecs => crate::webcodecs::install_webcodecs_prelude(vm),
            Lazy::Svg => {
                crate::view::run_prelude_module(vm, "rustomium:svg", SVG_PRELUDE, SVG_NATIVES)
            }
        }
    }
}

/// Where a lazily defined member lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum On {
    /// On the interface prototype object.
    Prototype,
    /// On the interface object itself (a static member).
    Interface,
}

/// A member of an interface that a lazily loaded prelude defines.
#[derive(Debug, Clone, Copy)]
struct Member {
    iface: &'static str,
    name: &'static str,
    on: On,
    /// The prelude replaces the member if it exists (stub it anyway).
    replace: bool,
}

const fn member(iface: &'static str, name: &'static str, on: On, replace: bool) -> Member {
    Member {
        iface,
        name,
        on,
        replace,
    }
}

/// Members of prototypes: interfaces, each with its members.
macro_rules! members {
    ($($iface:literal: $($name:literal)+;)+) => {
        &[$($(member($iface, $name, On::Prototype, false),)+)+]
    };
}

/// The attributes of `ARIAMixin` that reflect elements.
const ARIA_MEMBERS: &[Member] = members! {
    "Element": "ariaActiveDescendantElement" "ariaControlsElements" "ariaDescribedByElements" "ariaDetailsElements" "ariaErrorMessageElements" "ariaFlowToElements" "ariaLabelledByElements" "ariaOwnsElements";
};

const WORKERS_MEMBERS: &[Member] = &[member("Navigator", "serviceWorker", On::Prototype, false)];

/// The compatibility prelude replaces `URL.createObjectURL()` whatever it
/// was, and adds `blob()` to
/// `Response` and `Request` where missing.
const COMPAT_MEMBERS: &[Member] = &[
    member("URL", "createObjectURL", On::Interface, true),
    member("Response", "blob", On::Prototype, false),
    member("Request", "blob", On::Prototype, false),
];

/// Members the file system prelude adds in window realms (drag and drop).
const FS_MEMBERS: &[Member] = &[member(
    "DataTransferItem",
    "getAsFileSystemHandle",
    On::Prototype,
    false,
)];

/// `navigator.credentials`.
const CREDENTIALS_MEMBERS: &[Member] = &[member("Navigator", "credentials", On::Prototype, false)];

const ANIMATIONS_MEMBERS: &[Member] = &[
    member("Element", "animate", On::Prototype, false),
    member("Element", "getAnimations", On::Prototype, false),
    member("Document", "getAnimations", On::Prototype, false),
    member("Document", "timeline", On::Prototype, false),
    member("ShadowRoot", "getAnimations", On::Prototype, false),
];

/// `document.evaluate()` and the like.
const XPATH_MEMBERS: &[Member] = &[
    member("Document", "evaluate", On::Prototype, false),
    member("Document", "createExpression", On::Prototype, false),
    member("Document", "createNSResolver", On::Prototype, false),
];

const OBSERVABLE_MEMBERS: &[Member] = &[member("EventTarget", "when", On::Prototype, false)];

/// The style maps, and `CSS.px()` and the like.
const TYPED_OM_MEMBERS: &[Member] = &[
    member("HTMLElement", "attributeStyleMap", On::Prototype, false),
    member("SVGElement", "attributeStyleMap", On::Prototype, false),
    member("MathMLElement", "attributeStyleMap", On::Prototype, false),
    member("Element", "computedStyleMap", On::Prototype, false),
    member("CSSStyleRule", "styleMap", On::Prototype, false),
    member("CSS", "number", On::Interface, false),
    member("CSS", "percent", On::Interface, false),
    member("CSS", "em", On::Interface, false),
    member("CSS", "rem", On::Interface, false),
    member("CSS", "ex", On::Interface, false),
    member("CSS", "rex", On::Interface, false),
    member("CSS", "cap", On::Interface, false),
    member("CSS", "rcap", On::Interface, false),
    member("CSS", "ch", On::Interface, false),
    member("CSS", "rch", On::Interface, false),
    member("CSS", "ic", On::Interface, false),
    member("CSS", "ric", On::Interface, false),
    member("CSS", "lh", On::Interface, false),
    member("CSS", "rlh", On::Interface, false),
    member("CSS", "vw", On::Interface, false),
    member("CSS", "vh", On::Interface, false),
    member("CSS", "vi", On::Interface, false),
    member("CSS", "vb", On::Interface, false),
    member("CSS", "vmin", On::Interface, false),
    member("CSS", "vmax", On::Interface, false),
    member("CSS", "svw", On::Interface, false),
    member("CSS", "svh", On::Interface, false),
    member("CSS", "svi", On::Interface, false),
    member("CSS", "svb", On::Interface, false),
    member("CSS", "svmin", On::Interface, false),
    member("CSS", "svmax", On::Interface, false),
    member("CSS", "lvw", On::Interface, false),
    member("CSS", "lvh", On::Interface, false),
    member("CSS", "lvi", On::Interface, false),
    member("CSS", "lvb", On::Interface, false),
    member("CSS", "lvmin", On::Interface, false),
    member("CSS", "lvmax", On::Interface, false),
    member("CSS", "dvw", On::Interface, false),
    member("CSS", "dvh", On::Interface, false),
    member("CSS", "dvi", On::Interface, false),
    member("CSS", "dvb", On::Interface, false),
    member("CSS", "dvmin", On::Interface, false),
    member("CSS", "dvmax", On::Interface, false),
    member("CSS", "cqw", On::Interface, false),
    member("CSS", "cqh", On::Interface, false),
    member("CSS", "cqi", On::Interface, false),
    member("CSS", "cqb", On::Interface, false),
    member("CSS", "cqmin", On::Interface, false),
    member("CSS", "cqmax", On::Interface, false),
    member("CSS", "cm", On::Interface, false),
    member("CSS", "mm", On::Interface, false),
    member("CSS", "Q", On::Interface, false),
    member("CSS", "in", On::Interface, false),
    member("CSS", "pt", On::Interface, false),
    member("CSS", "pc", On::Interface, false),
    member("CSS", "px", On::Interface, false),
    member("CSS", "deg", On::Interface, false),
    member("CSS", "grad", On::Interface, false),
    member("CSS", "rad", On::Interface, false),
    member("CSS", "turn", On::Interface, false),
    member("CSS", "s", On::Interface, false),
    member("CSS", "ms", On::Interface, false),
    member("CSS", "Hz", On::Interface, false),
    member("CSS", "kHz", On::Interface, false),
    member("CSS", "dpi", On::Interface, false),
    member("CSS", "dpcm", On::Interface, false),
    member("CSS", "dppx", On::Interface, false),
    member("CSS", "fr", On::Interface, false),
];

const STORAGE_MEMBERS: &[Member] = &[member("Navigator", "storage", On::Prototype, false)];

/// The globals of the storage prelude in window realms.
const WINDOW_STORAGE_GLOBALS: &[&str] = &[
    "localStorage",
    "sessionStorage",
    "Storage",
    "StorageEvent",
    "DOMStringList",
    "indexedDB",
    "caches",
    "IDBFactory",
    "IDBDatabase",
    "IDBObjectStore",
    "IDBIndex",
    "IDBTransaction",
    "IDBRequest",
    "IDBOpenDBRequest",
    "IDBCursor",
    "IDBCursorWithValue",
    "IDBKeyRange",
    "IDBVersionChangeEvent",
    "IDBRecord",
    "Cache",
    "CacheStorage",
    "StorageManager",
];

/// `Navigator` members the storage prelude defines in window realms.
const WINDOW_STORAGE_MEMBERS: &[Member] = &[
    member("Navigator", "storage", On::Prototype, false),
    member("Navigator", "webkitTemporaryStorage", On::Prototype, false),
    member("Navigator", "webkitPersistentStorage", On::Prototype, false),
];

/// The globals of the canvas prelude.
const CANVAS_GLOBALS: &[&str] = &[
    "CanvasRenderingContext2D",
    "OffscreenCanvasRenderingContext2D",
    "OffscreenCanvas",
    "ImageBitmapRenderingContext",
    "CanvasGradient",
    "CanvasPattern",
    "TextMetrics",
    "ImageData",
    "ImageBitmap",
    "Path2D",
    "CanvasFilter",
    "createImageBitmap",
    "WebGLRenderingContext",
    "WebGL2RenderingContext",
    "WebGLObject",
    "WebGLBuffer",
    "WebGLTexture",
    "WebGLRenderbuffer",
    "WebGLFramebuffer",
    "WebGLProgram",
    "WebGLShader",
    "WebGLVertexArrayObject",
    "WebGLSampler",
    "WebGLQuery",
    "WebGLSync",
    "WebGLTransformFeedback",
    "WebGLActiveInfo",
    "WebGLShaderPrecisionFormat",
    "WebGLUniformLocation",
    "WebGLContextEvent",
];

/// `HTMLCanvasElement` members the canvas prelude defines.
const CANVAS_MEMBERS: &[Member] = &[
    member("HTMLCanvasElement", "getContext", On::Prototype, false),
    member("HTMLCanvasElement", "toDataURL", On::Prototype, false),
    member("HTMLCanvasElement", "toBlob", On::Prototype, false),
    member(
        "HTMLCanvasElement",
        "transferControlToOffscreen",
        On::Prototype,
        false,
    ),
];

/// The element members the capture prelude defines.
const CAPTURE_MEMBERS: &[Member] = &[
    member("HTMLCanvasElement", "captureStream", On::Prototype, false),
    member("HTMLMediaElement", "captureStream", On::Prototype, false),
];

/// The globals of the SVG DOM prelude.
const SVG_GLOBALS: &[&str] = &[
    "SVGLength",
    "SVGAngle",
    "SVGNumber",
    "SVGTransform",
    "SVGPreserveAspectRatio",
    "SVGUnitTypes",
    "SVGNumberList",
    "SVGLengthList",
    "SVGPointList",
    "SVGTransformList",
    "SVGStringList",
    "SVGAnimatedString",
    "SVGAnimatedEnumeration",
    "SVGAnimatedNumber",
    "SVGAnimatedInteger",
    "SVGAnimatedBoolean",
    "SVGAnimatedLength",
    "SVGAnimatedAngle",
    "SVGAnimatedRect",
    "SVGAnimatedPreserveAspectRatio",
    "SVGAnimatedNumberList",
    "SVGAnimatedLengthList",
    "SVGAnimatedTransformList",
];

/// The interface members the SVG DOM prelude defines (in its order).
const SVG_MEMBERS: &[Member] = members! {
    "SVGElement": "className" "ownerSVGElement" "viewportElement";
    "SVGGraphicsElement": "transform" "requiredExtensions" "systemLanguage" "getBBox" "getCTM"
        "getScreenCTM";
    "SVGAnimationElement": "requiredExtensions" "systemLanguage" "targetElement";
    "SVGUseElement": "href" "x" "y" "width" "height";
    "SVGImageElement": "href" "preserveAspectRatio" "x" "y" "width" "height";
    "SVGAElement": "href" "target" "download" "ping" "rel" "relList";
    "SVGGradientElement": "href" "gradientUnits" "gradientTransform" "spreadMethod";
    "SVGPatternElement": "href" "viewBox" "preserveAspectRatio" "x" "y" "width" "height"
        "patternUnits" "patternContentUnits" "patternTransform";
    "SVGTextPathElement": "href" "startOffset" "method" "spacing" "side";
    "SVGScriptElement": "href" "type" "async";
    "SVGFEImageElement": "href" "preserveAspectRatio" "x" "y" "width" "height" "result"
        "crossOrigin";
    "SVGMPathElement": "href";
    "SVGSVGElement": "viewBox" "preserveAspectRatio" "x" "y" "width" "height"
        "getIntersectionList" "getEnclosureList" "checkIntersection" "checkEnclosure"
        "deselectAll" "createSVGNumber" "createSVGLength" "createSVGAngle" "createSVGPoint"
        "createSVGMatrix" "createSVGRect" "createSVGTransform" "createSVGTransformFromMatrix"
        "getElementById" "suspendRedraw" "unsuspendRedraw" "unsuspendRedrawAll" "forceRedraw"
        "pauseAnimations" "unpauseAnimations" "animationsPaused" "getCurrentTime" "setCurrentTime";
    "SVGSymbolElement": "viewBox" "preserveAspectRatio";
    "SVGMarkerElement": "viewBox" "preserveAspectRatio" "refX" "refY" "markerWidth" "markerHeight"
        "markerUnits" "orientType" "orientAngle" "orient" "setOrientToAuto" "setOrientToAngle";
    "SVGViewElement": "viewBox" "preserveAspectRatio";
    "SVGForeignObjectElement": "x" "y" "width" "height";
    "SVGRectElement": "x" "y" "width" "height" "rx" "ry";
    "SVGFilterElement": "x" "y" "width" "height" "filterUnits" "primitiveUnits";
    "SVGMaskElement": "x" "y" "width" "height" "maskUnits" "maskContentUnits";
    "SVGGeometryElement": "pathLength" "isPointInFill" "isPointInStroke" "getTotalLength"
        "getPointAtLength";
    "SVGCircleElement": "cx" "cy" "r";
    "SVGEllipseElement": "cx" "cy" "rx" "ry";
    "SVGLineElement": "x1" "y1" "x2" "y2";
    "SVGPolylineElement": "points" "animatedPoints";
    "SVGPolygonElement": "points" "animatedPoints";
    "SVGTextContentElement": "textLength" "lengthAdjust" "getNumberOfChars"
        "getComputedTextLength" "getSubStringLength" "getStartPositionOfChar"
        "getEndPositionOfChar" "getExtentOfChar" "getRotationOfChar" "getCharNumAtPosition"
        "selectSubString";
    "SVGTextPositioningElement": "x" "y" "dx" "dy" "rotate";
    "SVGLinearGradientElement": "x1" "y1" "y2" "x2";
    "SVGRadialGradientElement": "cx" "cy" "r" "fx" "fy" "fr";
    "SVGStopElement": "offset";
    "SVGClipPathElement": "clipPathUnits" "transform";
    "SVGStyleElement": "type" "media" "title" "disabled";
    "SVGFEBlendElement": "x" "y" "width" "height" "result" "in1" "in2" "mode";
    "SVGFEColorMatrixElement": "x" "y" "width" "height" "result" "in1" "type" "values";
    "SVGFEComponentTransferElement": "x" "y" "width" "height" "result" "in1";
    "SVGFECompositeElement": "x" "y" "width" "height" "result" "in1" "in2" "operator" "k1" "k2"
        "k3" "k4";
    "SVGFEConvolveMatrixElement": "x" "y" "width" "height" "result" "in1" "orderX" "orderY"
        "kernelMatrix" "divisor" "bias" "targetX" "targetY" "edgeMode" "kernelUnitLengthX"
        "kernelUnitLengthY" "preserveAlpha";
    "SVGFEDiffuseLightingElement": "x" "y" "width" "height" "result" "in1" "surfaceScale"
        "diffuseConstant" "kernelUnitLengthX" "kernelUnitLengthY";
    "SVGFEDisplacementMapElement": "x" "y" "width" "height" "result" "in1" "in2" "scale"
        "xChannelSelector" "yChannelSelector";
    "SVGFEDropShadowElement": "x" "y" "width" "height" "result" "in1" "dx" "dy" "stdDeviationX"
        "stdDeviationY" "setStdDeviation";
    "SVGFEFloodElement": "x" "y" "width" "height" "result";
    "SVGFEGaussianBlurElement": "x" "y" "width" "height" "result" "in1" "stdDeviationX"
        "stdDeviationY" "edgeMode" "setStdDeviation";
    "SVGFEMergeElement": "x" "y" "width" "height" "result";
    "SVGFEMorphologyElement": "x" "y" "width" "height" "result" "in1" "operator" "radiusX"
        "radiusY";
    "SVGFEOffsetElement": "x" "y" "width" "height" "result" "in1" "dx" "dy";
    "SVGFESpecularLightingElement": "x" "y" "width" "height" "result" "in1" "surfaceScale"
        "specularConstant" "specularExponent" "kernelUnitLengthX" "kernelUnitLengthY";
    "SVGFETileElement": "x" "y" "width" "height" "result" "in1";
    "SVGFETurbulenceElement": "x" "y" "width" "height" "result" "baseFrequencyX" "baseFrequencyY"
        "numOctaves" "seed" "stitchTiles" "type";
    "SVGFEMergeNodeElement": "in1";
    "SVGComponentTransferFunctionElement": "type" "tableValues" "slope" "intercept" "amplitude"
        "exponent" "offset";
    "SVGFEDistantLightElement": "azimuth" "elevation";
    "SVGFEPointLightElement": "x" "y" "z";
    "SVGFESpotLightElement": "x" "y" "z" "pointsAtX" "pointsAtY" "pointsAtZ" "limitingConeAngle"
        "specularExponent";
    "Document": "rootElement";
};

/// The SVG DOM prelude.
pub(crate) const SVG_PRELUDE: &str = include_str!("../svg.js");

const SVG_NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("isStub", 2, n_is_stub),
    ("trustedString", 3, crate::trusted_types::n_trusted_string),
    ("isElement", 2, crate::dom::svg::n_is_element),
    ("nodeList", 1, crate::dom::svg::n_node_list),
    ("relList", 1, crate::dom::svg::n_rel_list),
    ("svgGeometry", 2, crate::view::n_svg_geometry),
    ("svgPath", 3, crate::compat::n_svg_path),
    ("scroll", 0, crate::view::n_scroll),
];

/// `N.isStub(o, name)` (svg.js): whether `o[name]` is its stub.
fn n_is_stub(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(o) = c.arg(0) else {
        return Ok(Value::Bool(false));
    };
    let name = vm.to_string(&c.arg(1))?.to_rust_string();
    Ok(Value::Bool(stub_at(vm, o, &name, Lazy::Svg).is_some()))
}

/// `N.lazySvg()` (compat.js): the stubs of svg.js.
pub(crate) fn n_lazy_svg(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    install(vm, Lazy::Svg);
    Ok(Value::Undefined)
}

// Stub slots: [prelude name, property name, holder object, then (global
// stubs) the prototype of each of the prelude's members, or undefined].
const SLOT_WHICH: usize = 0;
const SLOT_NAME: usize = 1;
const SLOT_HOLDER: usize = 2;
const SLOT_PROTOS: usize = 3;

fn native_slots(vm: &Vm, f: ObjRef) -> Option<&[Value]> {
    match &vm.obj_for_kind(f).kind {
        ObjectKind::Native(n) => Some(&n.slots),
        _ => None,
    }
}

fn slots(vm: &Vm, f: ObjRef) -> Option<(Lazy, String, ObjRef)> {
    let s = native_slots(vm, f)?;
    let text = |v: Option<&Value>| match v {
        Some(Value::String(s)) => Some(s.to_rust_string()),
        _ => None,
    };
    let which = Lazy::from_name(&text(s.get(SLOT_WHICH))?)?;
    let name = text(s.get(SLOT_NAME))?;
    let Some(Value::Object(holder)) = s.get(SLOT_HOLDER) else {
        return None;
    };
    Some((which, name, *holder))
}

/// The stub getter at `holder[name]`, if it is still the stub of `which`.
fn stub_at(vm: &Vm, holder: ObjRef, name: &str, which: Lazy) -> Option<ObjRef> {
    let d = vm.ordinary_get_own(holder, &PropertyKey::from(name))?;
    match d.get {
        Some(Value::Object(g))
            if slots(vm, g).is_some_and(|(w, n, h)| w == which && n == name && h == holder) =>
        {
            Some(g)
        }
        _ => None,
    }
}

fn stub(
    vm: &mut Vm,
    which: Lazy,
    name: &str,
    holder: ObjRef,
    protos: &[Value],
    f: oxide_js::vm::NativeFn,
) -> ObjRef {
    let mut slots = vec![
        Value::str(which.name()),
        Value::str(name),
        Value::Object(holder),
    ];
    slots.extend_from_slice(protos);
    vm.new_native_with_slots(PropertyKey::from(name), 0, f, false, slots)
}

/// [`stub`] for a getter: marked as the getter of a property defined on
/// first use.
fn stub_getter(vm: &mut Vm, which: Lazy, name: &str, holder: ObjRef, protos: &[Value]) -> ObjRef {
    let g = stub(vm, which, name, holder, protos, lazy_get);
    vm.set_native_special(g, NativeSpecial::LazyProperty);
    g
}

/// The object holding `member` in the current realm (found through the
/// interface's global name).
fn holder_of(vm: &Vm, global: ObjRef, member: &Member) -> Option<ObjRef> {
    let ctor = match vm
        .ordinary_get_own(global, &PropertyKey::from(member.iface))?
        .value?
    {
        Value::Object(c) => c,
        _ => return None,
    };
    if member.on == On::Interface {
        return Some(ctor);
    }
    match vm
        .ordinary_get_own(ctor, &PropertyKey::from("prototype"))?
        .value?
    {
        Value::Object(p) => Some(p),
        _ => None,
    }
}

/// The interface object of a member's holder.
fn interface_of(vm: &Vm, holder: ObjRef, member: &Member) -> Option<ObjRef> {
    if member.on == On::Interface {
        return Some(holder);
    }
    match vm
        .ordinary_get_own(holder, &PropertyKey::from("constructor"))?
        .value?
    {
        Value::Object(c) => Some(c),
        _ => None,
    }
}

/// Installs the stubs of `which` in the current realm.
pub(crate) fn install(vm: &mut Vm, which: Lazy) {
    let global = vm.current_realm().global;
    let mut protos = Vec::new();
    for member in which.members() {
        let holder = holder_of(vm, global, member)
            // Members the interface already has stay as they are, unless
            // the prelude replaces them.
            .filter(|h| {
                member.replace
                    || vm
                        .ordinary_get_own(*h, &PropertyKey::from(member.name))
                        .is_none()
            });
        let Some(holder) = holder else {
            protos.push(Value::Undefined);
            continue;
        };
        protos.push(Value::Object(holder));
        let get = stub_getter(vm, which, member.name, holder, &[]);
        let enumerable = if member.on == On::Prototype || which.in_place() {
            attrs::ENUMERABLE
        } else {
            0
        };
        let set = which
            .in_place()
            .then(|| stub(vm, which, member.name, holder, &[], lazy_member_set));
        vm.define_accessor(
            holder,
            PropertyKey::from(member.name),
            Some(get),
            set,
            attrs::CONFIGURABLE | enumerable,
        );
    }
    if which.in_place() {
        // (Its load finds the members' holders by their interfaces.)
        protos.clear();
    }
    for name in which.globals() {
        if which.in_place()
            && vm
                .ordinary_get_own(global, &PropertyKey::from(*name))
                .is_some()
        {
            continue;
        }
        let get = stub_getter(vm, which, name, global, &protos);
        let set = stub(vm, which, name, global, &[], lazy_set);
        vm.define_accessor(
            global,
            PropertyKey::from(*name),
            Some(get),
            Some(set),
            attrs::CONFIGURABLE,
        );
    }
}

/// Runs the prelude `which` in the current realm (once): removes its stubs
/// and evaluates it. Returns whether it ran now.
pub(crate) fn load(vm: &mut Vm, which: Lazy) -> bool {
    if which.in_place() {
        return load_in_place(vm, which);
    }
    let global = vm.current_realm().global;
    let mut any = false;
    let mut protos: Vec<Value> = Vec::new();
    for name in which.globals() {
        if let Some(g) = stub_at(vm, global, name, which) {
            if protos.is_empty() {
                protos = native_slots(vm, g)
                    .map(|s| s.get(SLOT_PROTOS..).unwrap_or_default().to_vec())
                    .unwrap_or_default();
            }
            let _ = vm.delete(global, &PropertyKey::from(*name));
            any = true;
        }
    }
    // Prototype members. The prelude extends interfaces by their global
    // names, which a worker scope may have removed: put them back meanwhile.
    let mut restored = Vec::new();
    for (i, member) in which.members().iter().enumerate() {
        let holder = match protos.get(i) {
            Some(Value::Object(p)) => Some(*p),
            _ => holder_of(vm, global, member),
        };
        let Some(holder) = holder else { continue };
        if stub_at(vm, holder, member.name, which).is_none() {
            continue;
        }
        let _ = vm.delete(holder, &PropertyKey::from(member.name));
        any = true;
        if vm
            .ordinary_get_own(global, &PropertyKey::from(member.iface))
            .is_none()
            && !restored.contains(&member.iface)
            && let Some(ctor) = interface_of(vm, holder, member)
        {
            vm.define_value(
                global,
                PropertyKey::from(member.iface),
                Value::Object(ctor),
                attrs::WC,
            );
            restored.push(member.iface);
        }
    }
    if any {
        which.run(vm);
    }
    for iface in restored {
        let _ = vm.delete(global, &PropertyKey::from(iface));
    }
    any
}

/// [`load`] of a prelude that defines its properties over its stubs (see
/// [`Lazy::in_place`]): the stubs become plain accessors while it runs
/// (reading one then answers `undefined`), and the ones it did not
/// replace are removed afterwards.
fn load_in_place(vm: &mut Vm, which: Lazy) -> bool {
    thread_local! {
        /// A prelude loaded in place is running (its stubs are still there).
        static RUNNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if RUNNING.get() {
        return false;
    }
    let global = vm.current_realm().global;
    let mut stubs: Vec<(ObjRef, &'static str)> = Vec::new();
    for name in which.globals() {
        if stub_at(vm, global, name, which).is_some() {
            stubs.push((global, name));
        }
    }
    for member in which.members() {
        if let Some(holder) = holder_of(vm, global, member)
            && stub_at(vm, holder, member.name, which).is_some()
        {
            stubs.push((holder, member.name));
        }
    }
    if stubs.is_empty() {
        return false;
    }
    let accessors = |vm: &Vm, holder: ObjRef, name: &str| {
        vm.ordinary_get_own(holder, &PropertyKey::from(name))
            .map(|d| [d.get, d.set])
            .unwrap_or_default()
    };
    for &(holder, name) in &stubs {
        for f in accessors(vm, holder, name).into_iter().flatten() {
            if let Value::Object(f) = f {
                vm.set_native_special(f, NativeSpecial::None);
            }
        }
    }
    RUNNING.set(true);
    which.run(vm);
    RUNNING.set(false);
    for &(holder, name) in &stubs {
        if stub_at(vm, holder, name, which).is_some() {
            let _ = vm.delete(holder, &PropertyKey::from(name));
        }
    }
    // The prelude's classes get enumerable members (as at start-up, see
    // `view::enumerable_members`).
    for name in which.globals() {
        if let Some(Value::Object(c)) = vm
            .ordinary_get_own(global, &PropertyKey::from(*name))
            .and_then(|d| d.value)
        {
            crate::view::members_enumerable(vm, c);
        }
    }
    true
}

/// The setter of a member stub of a prelude loaded in place: loads it,
/// then assigns to the receiver again.
fn lazy_member_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some((which, name, holder)) = slots(vm, c.callee) else {
        return Ok(Value::Undefined);
    };
    load(vm, which);
    if stub_at(vm, holder, &name, which).is_some() || c.this.is_nullish() {
        return Ok(Value::Undefined);
    }
    vm.set_v(&c.this, PropertyKey::from(name.as_str()), c.arg(0), false)?;
    Ok(Value::Undefined)
}

/// The getter of a stub: loads the prelude, then reads the property.
fn lazy_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    // Once: a stub left in place (the prelude could not run) is an
    // ordinary accessor from now on.
    vm.set_native_special(c.callee, NativeSpecial::None);
    let Some((which, name, holder)) = slots(vm, c.callee) else {
        return Ok(Value::Undefined);
    };
    load(vm, which);
    // A stub still in place (the prelude could not run) would find itself
    // again.
    if stub_at(vm, holder, &name, which).is_some() {
        return Ok(Value::Undefined);
    }
    let global = vm.current_realm().global;
    if holder == global {
        let g = Value::Object(global);
        return vm.get_v(&g, &PropertyKey::from(name.as_str()));
    }
    if c.this.is_nullish() {
        return Ok(Value::Undefined);
    }
    // A member: read it from the receiver.
    vm.get_v(&c.this, &PropertyKey::from(name.as_str()))
}

/// The setter of a global stub: loads the prelude, then defines the global
/// as a data property with the value (as for a replaced interface object).
fn lazy_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some((which, name, holder)) = slots(vm, c.callee) else {
        return Ok(Value::Undefined);
    };
    load(vm, which);
    let key = PropertyKey::from(name.as_str());
    // An accessor the prelude defined (`localStorage`) takes the
    // assignment as such (no setter: ignored).
    if vm
        .ordinary_get_own(holder, &key)
        .is_some_and(|d| d.get.is_some() || d.set.is_some())
    {
        vm.set_v(&Value::Object(holder), key, c.arg(0), false)?;
        return Ok(Value::Undefined);
    }
    vm.define_value(holder, key, c.arg(0), attrs::WC);
    Ok(Value::Undefined)
}

/// `N.load(which)`: runs a lazily loaded prelude (tests, embedders).
pub(crate) fn n_load(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let which = vm.to_string(&c.arg(0))?.to_rust_string();
    Ok(Value::Bool(
        Lazy::from_name(&which).is_some_and(|w| load(vm, w)),
    ))
}
