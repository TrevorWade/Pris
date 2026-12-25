pub mod events;
pub mod methods;
pub mod protocol;
pub mod runtime;

pub use events::PrisEvent;
pub use methods::{
    AudioTrackEdit, BookmarkRecord, BufferBackendKind, CaptureModeKind, ClipRecord,
    ClipWindowConfig, DaemonHealthResponse, DaemonStatusResponse, DaemonVersionResponse,
    GameOverrideConfig, GameSummary, GenerateStoryboardParams, GenerateThumbnailParams,
    PrisSettings, RecorderStateKind, SaveClipParams, ShareProviderKind, ShareRecord,
    TrimClipParams, TrimSegment, UpdateClipParams,
};
pub use protocol::{
    JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, JSONRPC_VERSION,
};
pub use runtime::{
    default_data_dir, extract_bearer_token, read_runtime_info, remove_runtime_info,
    runtime_file_path, write_runtime_info, DaemonRuntimeInfo, RuntimeInfoError,
};

pub const IPC_PROTOCOL_VERSION: u32 = 1;
