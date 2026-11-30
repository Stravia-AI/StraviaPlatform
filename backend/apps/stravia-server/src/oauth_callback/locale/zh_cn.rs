use super::CallbackCopy;

pub(super) static COPY: CallbackCopy = CallbackCopy {
    lang: "zh-CN",
    complete_title: "登录授权已完成",
    complete_message: "授权成功。请返回 Stravia 保存此供应商。",
    failed_title: "登录授权失败",
    failed_message: "未能完成授权。请返回 Stravia 查看原因并重试。",
};
