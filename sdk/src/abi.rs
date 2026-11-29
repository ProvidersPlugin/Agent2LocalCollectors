use crate::{json, Error, Result, Value};

const MAX_MESSAGE: usize = 32 * 1024 * 1024;

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "agent2api")]
extern "C" {
    #[link_name = "call"]
    fn host_call(pointer: i32, length: i32) -> i32;
    #[link_name = "read"]
    fn host_read(pointer: i32, capacity: i32) -> i32;
}

pub fn allocate(length: i32) -> i32 {
    if length < 0 || length as usize > MAX_MESSAGE {
        return 0;
    }
    let buffer = vec![0_u8; length as usize].into_boxed_slice();
    Box::into_raw(buffer) as *mut u8 as i32
}

pub unsafe fn dispatch(
    pointer: i32,
    length: i32,
    handler: fn(&str, Value) -> Result<Value>,
) -> i64 {
    let result = if pointer <= 0 || length < 0 || length as usize > MAX_MESSAGE {
        Err(Error::new("采集插件输入长度无效"))
    } else {
        let buffer = Box::from_raw(std::ptr::slice_from_raw_parts_mut(
            pointer as *mut u8,
            length as usize,
        ));
        let input = serde_json::from_slice::<Value>(&buffer)
            .map_err(|_| Error::new("采集插件输入不是有效 JSON"));
        drop(buffer);
        input.and_then(|mut val| {
            let method = val
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let params = val
                .as_object_mut()
                .and_then(|o| o.remove("params"))
                .unwrap_or(Value::Null);
            drop(val);
            handler(&method, params)
        })
    };

    let reply = match result {
        Ok(val) => json!({ "result": val }),
        Err(err) => json!({ "error": err }),
    };
    let mut bytes = serde_json::to_vec(&reply).unwrap_or_default();
    if bytes.len() > MAX_MESSAGE {
        bytes = b"{\"error\":{\"message\":\"Collector response exceeds limit\"}}".to_vec();
    }
    let out_len = bytes.len() as u64;
    let out_ptr = Box::into_raw(bytes.into_boxed_slice()) as *mut u8 as u32;
    ((out_len << 32) | out_ptr as u64) as i64
}

pub fn host(method: &str, params: Value) -> Result<Value> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (method, params);
        Err(Error::new("本机采集插件只能由 Wasm 宿主调用"))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let bytes = serde_json::to_vec(&json!({ "method": method, "params": params }))
            .map_err(|_| Error::new("宿主调用编码失败"))?;
        if bytes.len() > MAX_MESSAGE {
            return Err(Error::new("宿主调用请求过大"));
        }
        let len = unsafe { host_call(bytes.as_ptr() as i32, bytes.len() as i32) };
        if len < 0 || len as usize > MAX_MESSAGE {
            return Err(Error::new("主程序返回长度无效"));
        }
        let mut buf = vec![0_u8; len as usize];
        if unsafe { host_read(buf.as_mut_ptr() as i32, len) } != len {
            return Err(Error::new("主程序返回内容不完整"));
        }
        let envelope: Value =
            serde_json::from_slice(&buf).map_err(|_| Error::new("主程序返回不是有效 JSON"))?;
        if let Some(err_val) = envelope.get("error") {
            let err: Error = serde_json::from_value(err_val.clone())
                .unwrap_or_else(|_| Error::new("主程序调用失败"));
            return Err(err);
        }
        envelope
            .get("result")
            .cloned()
            .ok_or_else(|| Error::new("主程序缺少返回结果"))
    }
}
