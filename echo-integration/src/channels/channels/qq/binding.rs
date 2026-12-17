//! QQ 开放平台的短期扫码绑定。临时解密密钥始终留在原生端。
use super::channel::QqConfig;
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde_json::{Value, json};

pub struct Binding {
    http: reqwest::Client,
    task: String,
    key: [u8; 32],
}

pub enum Progress {
    Waiting,
    Expired,
    Bound(QqConfig),
}

async fn request(
    http: &reqwest::Client,
    operation: &str,
    body: Value,
) -> Result<Value, &'static str> {
    let mut response = http
        .post(format!("https://q.qq.com/lite/{operation}"))
        .json(&body)
        .send()
        .await
        .map_err(|_| "QQ 绑定服务暂不可用")?;
    if response.status() != 200 {
        return Err("QQ 绑定服务请求失败");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "无法读取 QQ 响应")? {
        if bytes.len().saturating_add(chunk.len()) > 65536 {
            return Err("QQ 绑定响应过长");
        }
        bytes.extend_from_slice(&chunk);
    }
    let mut reply: Value = serde_json::from_slice(&bytes).map_err(|_| "QQ 绑定响应无效")?;
    if reply["retcode"].as_i64() != Some(0) {
        return Err("QQ 未接受绑定请求");
    }
    Ok(reply["data"].take())
}
impl Binding {
    pub async fn begin() -> Result<Self, &'static str> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|_| "无法初始化 QQ 绑定服务")?;
        let key = rand::random::<[u8; 32]>();
        let data = request(
            &http,
            "create_bind_task",
            json!({"key":STANDARD.encode(key)}),
        )
        .await?;
        let task = data["task_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 1024)
            .ok_or("QQ 未返回绑定任务")?
            .to_owned();
        Ok(Self { http, task, key })
    }
    pub fn qr_url(&self) -> String {
        let params = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("task_id", &self.task)
            .append_pair("source", "echo")
            .append_pair("_wv", "2")
            .finish();
        format!("https://q.qq.com/qqbot/openclaw/connect.html?{params}")
    }
    pub async fn poll(&self) -> Result<Progress, &'static str> {
        let data = request(&self.http, "poll_bind_result", json!({"task_id":self.task})).await?;
        match data["status"].as_i64() {
            Some(0 | 1) => Ok(Progress::Waiting),
            Some(3) => Ok(Progress::Expired),
            Some(2) => decode(&self.key, &data)
                .map(Progress::Bound)
                .ok_or("QQ 返回的绑定凭据无效"),
            _ => Err("QQ 绑定状态未知"),
        }
    }
}
fn decode(key: &[u8], data: &Value) -> Option<QqConfig> {
    let app = data["bot_appid"]
        .as_u64()
        .map(|v| v.to_string())
        .or_else(|| data["bot_appid"].as_str().map(str::to_owned))?;
    if app.is_empty() || !app.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut buf = STANDARD.decode(data["bot_encrypt_secret"].as_str()?).ok()?;
    let (nonce, body) = buf.split_at_mut_checked(12)?;
    let cipher = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).ok()?);
    let text = std::str::from_utf8(
        cipher
            .open_in_place(
                Nonce::try_assume_unique_for_key(nonce).ok()?,
                Aad::empty(),
                body,
            )
            .ok()?,
    )
    .ok()?;
    (!text.trim().is_empty()).then(|| QqConfig::new(app, text))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn qq_binding_requires_authentic_tag_and_binds_task_url()
    -> Result<(), Box<dyn std::error::Error>> {
        let key = [4; 32];
        let cipher =
            LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).map_err(|_| "fixture key")?);
        let mut bytes = b"synthetic".to_vec();
        cipher
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key([2; 12]),
                Aad::empty(),
                &mut bytes,
            )
            .map_err(|_| "fixture seal")?;
        let payload = json!({"bot_appid":234,"bot_encrypt_secret":STANDARD.encode([&[2u8;12][..],bytes.as_slice()].concat())});
        let account = decode(&key, &payload).ok_or("unable to decode")?;
        assert_eq!(account.app_id, "234");
        assert_eq!(account.client_secret, "synthetic");
        assert!(!format!("{account:?}").contains("synthetic"));
        assert!(decode(&[9; 32], &payload).is_none());
        assert!(decode(&key, &json!({"bot_appid":"1","bot_encrypt_secret":"AA=="})).is_none());
        let binding = Binding {
            http: reqwest::Client::builder().build()?,
            task: "a&b=c".into(),
            key,
        };
        assert!(
            binding
                .qr_url()
                .contains("task_id=a%26b%3Dc&source=echo&_wv=2")
        );
        Ok(())
    }
}
