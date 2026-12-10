pub(super) struct DataPolicy;

impl crate::ext::Extension for DataPolicy {
    fn name(&self) -> &'static str {
        "data-policy"
    }

    fn on_request(&self, ctx: &mut crate::ext::RequestCtx<'_>) -> crate::ext::Flow {
        crate::services::data_policy::DataPolicyExtension.on_request(ctx)
    }

    fn on_attempt(&self, ctx: &mut crate::ext::AttemptCtx<'_>) -> crate::ext::Flow {
        crate::services::data_policy::DataPolicyExtension.on_attempt(ctx)
    }
}
