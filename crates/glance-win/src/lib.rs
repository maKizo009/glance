pub mod abort_hook;
pub mod dpi;
pub mod engine;
pub mod input;
pub mod uia_worker;
pub mod vision;
pub mod windows_enum;

pub use abort_hook::HumanAbortMonitor;
pub use dpi::{init_dpi_awareness, virtual_screen_rect};
pub use engine::{
    ActResult, ActStep, CaptureOptions, CaptureResult, DesktopEngine, FillField, FillFieldResult,
    FillFormResult, NavigateResult, ObserveOptions, ObserveResult, ObserveScope, ObserveSource,
    OcrPolicy, StepExpectation, WaitCondition,
};
pub use input::PaceMode;
pub use windows_enum::{is_process_elevated, is_self_elevated, list_windows};
