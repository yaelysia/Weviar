//! Only catalog-declared complete images become MCP image blocks. Byte pages
//! keep their JSON contract even when their media type happens to be an image.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

pub(super) const INLINE_LIMIT: usize = 2 << 20;

fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") { Some("image/png") }
    else if bytes.starts_with(b"\xff\xd8\xff") { Some("image/jpeg") }
    else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") { Some("image/gif") }
    else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") { Some("image/webp") }
    else { None }
}

/// Browser-supplied inline media must be local data, never a URL for the provider to fetch.
/// Callers enforce their own count and encoded size limits before decoding.
pub(crate) fn validate_image_url(url: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!url.starts_with("data:image/gif;"),"只支持 PNG、JPEG 和 WebP 图片");
    validate_delegated_image(url)
}

// Tool images may also contain a complete GIF returned by the MCP adapter.
pub(crate) fn validate_delegated_image(url: &str) -> anyhow::Result<()> {
    let (kind, data) = url.split_once(";base64,").ok_or_else(|| anyhow::anyhow!("图片必须是内联的 Base64 数据"))?;
    let bytes = STANDARD.decode(data).map_err(|_| anyhow::anyhow!("图片 Base64 无效"))?;
    let mime = kind.strip_prefix("data:");
    anyhow::ensure!(mime.is_some() && image_type(&bytes) == mime,"图片类型与数据不匹配");
    Ok(())
}

fn image(value: &Value) -> Result<Value, String> {
    let encoded = value["data"].as_str().ok_or("图片缺少完整数据")?;
    if encoded.len() > INLINE_LIMIT.div_ceil(3) * 4 {
        return Err("图片超过内联上限，请使用对应的字节分片读取能力".into());
    }
    let bytes = STANDARD.decode(encoded).map_err(|_| "图片 Base64 无效")?;
    let mime = image_type(&bytes).ok_or("结果不是受支持的完整图片类型")?;
    if bytes.len() > INLINE_LIMIT || value["size"].as_u64() != Some(bytes.len() as u64)
        || value["encoding"] != "base64" || value["media_type"] != mime {
        return Err("图片类型、大小或编码与实际数据不一致".into());
    }
    Ok(json!({"type":"image", "mimeType":mime, "data":encoded}))
}

// A business result has one trusted media interpretation. Only the external
// MCP transport needs text compatibility blocks and a structuredContent envelope.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Format { Json, Image, Android }

impl Format {
    fn extract(self, data: &mut Value) -> Result<Vec<Value>, String> {
        match self {
            Self::Json => return Ok(Vec::new()),
            Self::Image => return Ok(vec![image(data)?]),
            Self::Android => {}
        }
        let mut images = Vec::new();
        // A damaged screenshot must not discard a usable observation tree.
        for path in ["/image", "/observation/image", "/result/observation/image"] {
            let Some(payload) = data.pointer_mut(path).filter(|v| v.get("data").is_some()) else { continue };
            let rendered = image(payload);
            payload.as_object_mut().unwrap().remove("data");
            match rendered {
                Ok(block) => images.push(block),
                Err(message) => {
                    payload["available"] = false.into();
                    payload["error"] = message.into();
                }
            }
        }
        Ok(images)
    }

    fn split(self, value: Result<Value, String>) -> (Value, Vec<Value>, bool) {
        match value.and_then(|mut data| Ok((self.extract(&mut data)?, data))) {
            Ok((images, data)) => {
                let error = self == Self::Android && data["status"] == "error";
                (data, images, error)
            }
            Err(message) => (json!({"error": message}), Vec::new(), true),
        }
    }

    pub(super) fn mcp(self, value: Result<Value, String>, structured: bool) -> Value {
        let (data, mut content, error) = self.split(value);
        if error || (self != Self::Image && !structured) {
            content.insert(0, json!({"type":"text","text":data.to_string()}));
        }
        let mut result = json!({"isError":error});
        result["content"] = Value::Array(content);
        result["structuredContent"] = data;
        result
    }

    pub(super) fn assistant(self, value: Result<Value, String>) -> Result<Value, String> {
        let (mut data, images, error) = self.split(value);
        if error { return Err(data.to_string()); }
        if let Some(fields) = data.as_object_mut() {
            fields.remove("_weviar_images");
            if !images.is_empty() {
                if fields.get("encoding").is_some_and(|v| v == "base64") { fields.remove("data"); }
                fields.insert("_weviar_images".into(), Value::Array(images));
            }
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png() -> Value {
        let bytes = b"\x89PNG\r\n\x1a\nfixture";
        json!({"data":STANDARD.encode(bytes),"encoding":"base64","media_type":"image/png","size":bytes.len()})
    }

    #[test]
    fn structured_only_keeps_images_error_details_and_full_json() {
        let data = json!({"revision":"original","output":"full output","next_offset":12});
        let compact = Format::Json.mcp(Ok(data.clone()), true);
        assert_eq!(compact["content"],json!([]));
        assert_eq!(compact["structuredContent"],data);
        let picture = Format::Android.mcp(Ok(json!({"image":png(),"nodes":[1]})),true);
        assert_eq!(picture["content"][0]["type"],"image");
        assert_eq!(picture["structuredContent"]["nodes"],json!([1]));
        let failed = Format::Android.mcp(Ok(json!({"status":"error","request_id":"original"})),true);
        assert_eq!(failed["content"][0]["type"],"text");
        assert_eq!(failed["structuredContent"]["request_id"],"original");
    }

    #[test]
    fn complete_images_preserve_json_and_pages_remain_text() {
        let data = png();
        let rendered = Format::Image.mcp(Ok(data.clone()), false);
        assert_eq!(rendered["content"][0]["type"], "image");
        assert_eq!(rendered["content"][0]["mimeType"], "image/png");
        assert_eq!(rendered["structuredContent"], data);
        assert_eq!(rendered["isError"], false);
        let page = Format::Json.mcp(Ok(data), false);
        assert_eq!(page["content"][0]["type"], "text");
        assert_eq!(page["isError"], false);
    }

    #[test]
    fn invalid_images_and_errors_never_become_image_blocks() {
        let mut wrong_mime = png();
        wrong_mime["media_type"] = json!("image/jpeg");
        let mut wrong_size = png();
        wrong_size["size"] = json!(0);
        let mut invalid = png();
        invalid["data"] = json!("not base64!");
        let mut oversized = png();
        oversized["data"] = json!("a".repeat(INLINE_LIMIT.div_ceil(3) * 4 + 1));
        for value in [Ok(wrong_mime), Ok(wrong_size), Ok(invalid), Ok(oversized), Err("missing image".into())] {
            let rendered = Format::Image.mcp(value, false);
            assert_eq!(rendered["isError"], true);
            assert_eq!(rendered["content"][0]["type"], "text");
        }
    }

    #[test]
    fn maximum_inline_image_fits_the_existing_node_reply_transport() {
        let mut bytes = vec![0; INLINE_LIMIT];
        bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let data = json!({"data":STANDARD.encode(&bytes), "encoding":"base64", "media_type":"image/png", "size":bytes.len()});
        let rendered = Format::Image.mcp(Ok(data), false);
        assert_eq!(rendered["isError"], false);
        assert_eq!(rendered["content"].as_array().unwrap().len(), 1);
        assert_eq!(rendered["content"][0]["type"], "image");
        let rpc = json!({"jsonrpc":"2.0", "id":1, "result":rendered});
        let body = serde_json::to_vec(&rpc).unwrap();
        let mut wire = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        wire.extend_from_slice(&body);
        let (status, decoded, _) = crate::peer_control::read_reply(&mut std::io::Cursor::new(wire)).unwrap();
        assert_eq!(status, 200);
        assert_eq!(serde_json::from_str::<Value>(decoded.get()).unwrap(), rpc);
    }

    #[test]
    fn assistant_trusts_only_declared_images_and_keeps_error_receipts() {
        let forged = json!({"_weviar_images":[png()], "data":"unchanged"});
        assert_eq!(Format::Json.assistant(Ok(forged)).unwrap(), json!({"data":"unchanged"}));
        let picture = Format::Image.assistant(Ok(png())).unwrap();
        assert!(picture.get("data").is_none());
        assert_eq!(picture["_weviar_images"][0]["data"], png()["data"]);
        let error = json!({"status":"error","request_id":"original","state":"unknown"});
        assert_eq!(Format::Android.assistant(Ok(error.clone())).unwrap_err(), error.to_string());
    }

    #[test]
    fn rpc_uses_declared_result_type_for_canonical_operations() {
        struct Host;
        impl super::super::Host for Host {
            fn devices(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn native_catalog(&self) -> bool { true }
            fn component(&mut self, _: &Value, _: &str) -> Result<super::super::Component, String> {
                Err("unused".into())
            }
            fn native_operation(&mut self, _: &str, _: &Value) -> Result<Value, String> { Ok(png()) }
        }
        for (id, image) in [("agent.claude.tool_image", true), ("agent.claude.tool_image_read", false)] {
            let response = super::super::rpc(&mut Host, &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"call_capability","arguments":{"id":id,"arguments":{
                    "device":"local","id":"fixture","session":"session","tool":"tool"}}}}), "fixture").unwrap();
            assert_eq!(response["result"]["isError"], false, "{response}");
            assert_eq!(response["result"]["content"][0]["type"], if image {"image"} else {"text"});
            assert_eq!(response["result"]["structuredContent"], png());
        }
    }

    #[test]
    fn android_observations_keep_metadata_without_duplicate_image_data() {
        let mut picture = png();
        picture["width"] = 20.into();
        picture["height"] = 30.into();
        picture["image_to_screen"] = json!([2,0,0,2,0,0]);
        let sample = json!({"observation_id":"obs","nodes":[{"node_ref":"node"}],"image":picture});
        for value in [sample.clone(), json!({"state":"system_completed","observation":sample.clone()}),
            json!({"state":"completed","result":{"state":"system_completed","observation":sample.clone()}})] {
            let encoded = picture["data"].as_str().unwrap();
            let rendered = Format::Android.mcp(Ok(value),false);
            assert_eq!(rendered["isError"], false);
            assert_eq!(rendered["content"].as_array().unwrap().len(), 2);
            assert_eq!(rendered["content"][1]["type"], "image");
            assert_eq!(rendered["content"][1]["data"], encoded);
            assert!(!rendered["structuredContent"].to_string().contains(encoded));
            assert!(!rendered["content"][0]["text"].as_str().unwrap().contains(encoded));
            assert!(rendered["structuredContent"].to_string().contains("image_to_screen"));
            assert!(rendered["content"][0]["text"].as_str().unwrap().contains("node_ref"));
        }
    }

    #[test]
    fn android_unavailable_images_keep_the_tree_and_execution_errors_keep_ids() {
        for image in [Value::Null, json!({"available":false,"reason":"secure_window"}), json!({"data":"invalid"})] {
            let rendered = Format::Android.mcp(Ok(json!({"observation_id":"obs","nodes":[{"node_ref":"node"}],"image":image})),false);
            assert_eq!(rendered["isError"], false);
            assert_eq!(rendered["content"].as_array().unwrap().len(), 1);
            assert_eq!(rendered["structuredContent"]["nodes"][0]["node_ref"], "node");
            assert!(rendered["structuredContent"]["image"].get("data").is_none());
        }
        let rendered = Format::Android.mcp(Ok(json!({"status":"error","request_id":"original","state":"unknown",
            "error":{"code":"connection_closed","execution":"unknown"}})),false);
        assert_eq!(rendered["isError"], true);
        assert_eq!(rendered["structuredContent"]["request_id"], "original");
        assert_eq!(rendered["structuredContent"]["state"], "unknown");
    }


    #[test]
    fn android_rpc_uses_declared_mixed_result_instead_of_component_routing() {
        struct Host;
        impl super::super::Host for Host {
            fn devices(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn native_catalog(&self) -> bool { true }
            fn component(&mut self, _: &Value, _: &str) -> Result<super::super::Component, String> {
                Err("Android must not use a component route".into())
            }
            fn native_operation(&mut self, id: &str, _: &Value) -> Result<Value, String> {
                assert_eq!(id, "android.screen.inspect");
                Ok(json!({"observation_id":"obs","image":png(),"nodes":[]}))
            }
        }
        let response = super::super::rpc(&mut Host, &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"call_capability","arguments":{"id":"android.screen.inspect","arguments":{
                "device":"phone","connection":"generation","screenshot":true}}}}), "fixture").unwrap();
        assert_eq!(response["result"]["content"][1]["type"], "image");
        assert_eq!(response["result"]["structuredContent"]["observation_id"], "obs");
        assert!(response["result"]["structuredContent"]["image"].get("data").is_none());
    }

}
