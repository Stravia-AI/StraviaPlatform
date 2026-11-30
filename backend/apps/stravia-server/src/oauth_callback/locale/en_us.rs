use super::CallbackCopy;

pub(super) static COPY: CallbackCopy = CallbackCopy {
    lang: "en-US",
    complete_title: "Sign-in complete",
    complete_message: "Authorization succeeded. Return to Stravia to save this provider.",
    failed_title: "Sign-in failed",
    failed_message: "Authorization could not be completed. Return to Stravia for details and try again.",
};
