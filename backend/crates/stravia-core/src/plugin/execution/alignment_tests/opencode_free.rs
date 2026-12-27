use super::{
    DiscoverRequest, Gateway, Operation, OperationOutput, PreparedVendorExecution, ReportDetails,
    VendorCallContext, VendorRequest, execution_failure_status,
};

pub(super) async fn validate_model(
    gateway: &Gateway,
    prepared: &PreparedVendorExecution,
    request: &VendorRequest,
    context: &VendorCallContext,
    details: &mut ReportDetails,
) -> Result<(), &'static str> {
    // Discovery and inference share the same pinned component, credentials and
    // declared network policy. Never infer an OpenCode model on an assumed price.
    let VendorRequest::Infer(infer) = request else {
        return Ok(());
    };
    if prepared.vendor_id != "opencode-free" {
        return Ok(());
    }
    let model = &infer.model;
    if prepared.provider.model.as_deref() != Some(model.as_str())
        || !(model.ends_with("-free") || model == "big-pickle")
    {
        return Err("invalid_output");
    }
    let mut discovery = prepared.clone();
    discovery.kind = Operation::Discover;
    discovery.provider.model = None;
    discovery.provider.model_metadata = None;
    let result = gateway
        .execute_prepared_vendor_once(
            discovery,
            VendorRequest::Discover(DiscoverRequest::default()),
            context,
        )
        .await
        .map_err(|error| execution_failure_status(&error, details))?;
    match result.output {
        OperationOutput::Discover(response)
            if response.models.iter().any(|entry| entry.id == *model) =>
        {
            Ok(())
        }
        _ => Err("invalid_output"),
    }
}
