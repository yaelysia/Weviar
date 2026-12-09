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

pub(super) fn result(value: Result<Value, String>, complete_image: bool) -> Value {
    let value = value.and_then(|data| {
        let content = if complete_image { image(&data)? }
            else { json!({"type":"text", "text":data.to_string()}) };
        Ok(json!({"content":[content], "structuredContent":data, "isError":false}))
    });
    value.unwrap_or_else(|message| {
        let data = json!({"error":message});
        json!({"content":[{"type":"text","text":data.to_string()}], "structuredContent":data, "isError":true})
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png() -> Value {
        let bytes = b"\x89PNG\r\n\x1a\nfixture";
        json!({"data":STANDARD.encode(bytes),"encoding":"base64","media_type":"image/png","size":bytes.len()})
    }

    #[test]
    fn complete_images_preserve_json_and_pages_remain_text() {
        let data = png();
        let rendered = result(Ok(data.clone()), true);
        assert_eq!(rendered["content"][0]["type"], "image");
        assert_eq!(rendered["content"][0]["mimeType"], "image/png");
        assert_eq!(rendered["structuredContent"], data);
        assert_eq!(rendered["isError"], false);
        let page = result(Ok(data), false);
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
            let rendered = result(value, true);
            assert_eq!(rendered["isError"], true);
            assert_eq!(rendered["content"][0]["type"], "text");
        }
    }

    #[test]
    fn maximum_inline_image_fits_the_existing_node_reply_transport() {
        let mut bytes = vec![0; INLINE_LIMIT];
        bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let data = json!({"data":STANDARD.encode(&bytes), "encoding":"base64", "media_type":"image/png", "size":bytes.len()});
        let rendered = result(Ok(data), true);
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
}
