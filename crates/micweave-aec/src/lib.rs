//! MicWeave AEC: partitioned-block frequency-domain adaptive filter (default), LocalVQE GGML
//! bridge, legacy NLMS fallback, reference alignment and objective metrics.

pub mod align;
pub mod controller;
pub mod engine;
pub mod localvqe;
pub mod metrics;
pub mod nlms;
pub mod pfda;
pub mod stage;
pub mod tap;

pub use align::{
    estimate_delay, estimate_delay_envelope, estimate_delay_phat, DelayAligner, DelayEstimate,
    PhatEstimate, PHAT_MAX_CANDIDATES, PHAT_WHITEN_FLOOR_DB,
};
pub use controller::{create_engine, validate_aec_format, AecController, DEFAULT_FRAME_BUDGET_MS};
pub use engine::{AecDiagnostics, AecEngine, Backend};
pub use localvqe::{library_candidates, probe_library, LocalVqeEngine};
pub use metrics::{evaluate, segmental_snr, steady_state_erle, AecEvaluation};
pub use nlms::{NlmsAec, NlmsConfig};
pub use pfda::{PfdaAec, PfdaConfig, UpdateLaw};
pub use stage::{AecOutputStats, AecStage, AecTelemetry, ErleStats};
pub use tap::{write_wav_i16, AecPcmTap, PcmSnapshot, PCM_RATE, PCM_SECONDS};
