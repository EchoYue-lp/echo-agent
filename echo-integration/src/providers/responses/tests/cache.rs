use super::*;
#[test]
fn three_growing_prompts_keep_wire_prefix() -> Result<()> {
    let client = ResponsesClient::new(LlmConfig::for_provider(
        "openai",
        "https://api.openai.com/v1",
        "synthetic",
        "gpt-4.1",
        echo_core::llm::LlmApiProtocol::Responses,
    )?)?;
    crate::providers::assert_cache_wire_growth(|request| client.request_body(request, false))
}
