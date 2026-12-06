mod config;
mod metadata;
mod parser;
mod preview;
mod scanner;
mod usage;

use agent2api_collector_sdk::{
    export_collector, json,
    types::{PreviewInput, ScanInput},
    Error, Result, Value,
};

fn handle(method: &str, params: Value) -> Result<Value> {
    match method {
        "collector.info" => Ok(json!({
            "id": "kimi-cli",
            "name": "Kimi CLI",
            "supportsPreview": true,
            "supportsBackfillReasoning": false,
        })),
        "collector.scan" => {
            let input: ScanInput = serde_json::from_value(params)
                .map_err(|e| Error::new(format!("扫描参数无效：{e}")))?;
            let out = scanner::scan(input);
            serde_json::to_value(out).map_err(|e| Error::new(format!("编码扫描结果失败：{e}")))
        }
        "collector.preview" => {
            let input: PreviewInput = serde_json::from_value(params)
                .map_err(|e| Error::new(format!("预览参数无效：{e}")))?;
            let out = preview::preview(input)?;
            serde_json::to_value(out).map_err(|e| Error::new(format!("编码预览结果失败：{e}")))
        }
        _ => Err(Error::unsupported()),
    }
}

export_collector!(handle);
