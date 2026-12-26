//! 已对照头文件和实际设备验收的官方运行库。在线解析与离线导入共用同一准入表。

/// 稳定发布指向的不可变二进制构建标签。
pub const LLAMA_BUILD: &str = "b13368";
/// 对应的 libllama 稳定版本；仅版本相同不足以判定 ABI 兼容。
pub const LLAMA_RELEASE: &str = "v1.2.0";

/// 受支持的主包或同构建配套包；摘要针对未经解压的官方原始归档。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LlamaAsset {
    pub name: &'static str,
    pub sha256: &'static str,
    pub os: &'static str,
    pub arch: &'static str,
    pub variant: &'static str,
    pub cuda: Option<&'static str>,
    pub companion: bool,
    pub size_bytes: u64,
}

/// 只有在实际加载、探测和四款 GGUF 数值验收后才可增加新平台或加速后端。
pub const LLAMA_ASSETS: &[LlamaAsset] = &[LlamaAsset {
    name: "llama-b13368-bin-ubuntu-x64.tar.gz",
    sha256: "20bc773e5520fd593df1cd7f51d9845f4b7e565296fbda940db739727358ba83",
    os: "linux",
    arch: "x86_64",
    variant: "cpu",
    cuda: None,
    companion: false,
    size_bytes: 24_501_903,
}];
