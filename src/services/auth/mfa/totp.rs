//! TOTP 生成与校验。

use data_encoding::BASE32_NOPAD;
use rand::RngExt;

use crate::errors::{AsterError, MapAsterErr, Result};
use aster_forge_utils::numbers::{i64_to_u64, u64_to_usize};

const TOTP_SECRET_BYTES: usize = 20;
const TOTP_STEP_SECS: u64 = 30;
const TOTP_DIGITS: u32 = 6;
const TOTP_WINDOW_STEPS: i64 = 1;

/// 从 OS CSPRNG 生成新的 TOTP secret。
///
/// 返回原始字节；enrollment 编码与加密持久化由调用方负责。
pub fn generate_secret() -> Vec<u8> {
    let mut secret = vec![0_u8; TOTP_SECRET_BYTES];
    let mut rng = rand::rng();
    rng.fill(&mut secret[..]);
    secret
}

/// enrollment 载荷与 `otpauth://` URI 使用的 Base32（RFC 4648，无填充）编码。
pub fn encode_secret(secret: &[u8]) -> String {
    BASE32_NOPAD.encode(secret)
}

/// 解码 Base32 secret，容忍首尾空白与小写输入。
///
/// # Errors
/// 输入不是合法无填充 Base32 时返回校验错误。
pub fn decode_secret(secret: &str) -> Result<Vec<u8>> {
    BASE32_NOPAD
        .decode(secret.trim().to_ascii_uppercase().as_bytes())
        .map_err(|error| AsterError::validation_error(format!("invalid TOTP secret: {error}")))
}

/// 构造标准 `otpauth://totp/` enrollment URI，参数固定为本实现的常量
/// （SHA1、`TOTP_DIGITS` 位、`TOTP_STEP_SECS` 秒周期）。
pub fn otpauth_uri(secret_base32: &str, issuer: &str, account: &str) -> String {
    format!(
        "otpauth://totp/{}:{}?secret={}&issuer={}&algorithm=SHA1&digits={}&period={}",
        urlencoding::encode(issuer),
        urlencoding::encode(account),
        urlencoding::encode(secret_base32),
        urlencoding::encode(issuer),
        TOTP_DIGITS,
        TOTP_STEP_SECS
    )
}

/// 校验验证码是否命中当前或相邻时间步，不暴露命中的具体步；需要做重放防护时用
/// [`verify_code_matching_step`]。
///
/// # Errors
/// 格式非法的验证码返回校验错误。
pub fn verify_code(secret: &[u8], code: &str, now: chrono::DateTime<chrono::Utc>) -> Result<bool> {
    Ok(verify_code_matching_step(secret, code, now)?.is_some())
}

/// 验证并返回匹配的时间步；登录挑战与敏感确认用它做一次性消费记录。
pub fn verify_code_matching_step(
    secret: &[u8],
    code: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<u64>> {
    let normalized = normalize_code(code)?;
    let timestamp = i64_to_u64(now.timestamp(), "totp timestamp")?;
    let current_step = timestamp / TOTP_STEP_SECS;
    for offset in -TOTP_WINDOW_STEPS..=TOTP_WINDOW_STEPS {
        let step = if offset < 0 {
            current_step.saturating_sub(offset.unsigned_abs())
        } else {
            current_step.saturating_add(offset.unsigned_abs())
        };
        if totp_code(secret, step)? == normalized {
            return Ok(Some(step));
        }
    }
    Ok(None)
}

/// 重放记录的保留下界：早于该步的记录不会再被任何可接受窗口匹配，
/// 可以安全清理。边界额外留 2 步缓冲，吸收验证与清理之间的时钟推进。
pub fn replay_guard_min_step(now: chrono::DateTime<chrono::Utc>) -> i64 {
    now.timestamp()
        .checked_div(TOTP_STEP_SECS as i64)
        .unwrap_or(0)
        .saturating_sub(TOTP_WINDOW_STEPS)
        .saturating_sub(2)
}

/// 廉价形状检查（去除空白后须为 6 位 ASCII 数字），用于判断提交的字符串是否按 TOTP 尝试处理。
pub fn looks_like_code(code: &str) -> bool {
    let normalized = code.trim().replace(' ', "");
    normalized.len() == TOTP_DIGITS as usize && normalized.chars().all(|c| c.is_ascii_digit())
}

/// 计算包含 `now` 的时间步对应的验证码；测试向量与 fixture 辅助，不是验证路径。
///
/// # Errors
/// 时间戳超出范围时返回错误。
pub fn code_for_time(secret: &[u8], now: chrono::DateTime<chrono::Utc>) -> Result<String> {
    let timestamp = i64_to_u64(now.timestamp(), "totp timestamp")?;
    totp_code(secret, timestamp / TOTP_STEP_SECS)
}

fn normalize_code(code: &str) -> Result<String> {
    let normalized = code.trim().replace(' ', "");
    if !looks_like_code(&normalized) {
        return Err(AsterError::validation_error(
            "TOTP code must be a 6 digit number",
        ));
    }
    Ok(normalized)
}

fn totp_code(secret: &[u8], step: u64) -> Result<String> {
    let tag = aster_forge_crypto::hmac_sign(
        aster_forge_crypto::HmacAlgorithm::Sha1,
        secret,
        &step.to_be_bytes(),
    )
    .map_aster_err_ctx("invalid TOTP secret", AsterError::internal_error)?;
    let digest = tag.as_bytes();
    let offset = digest
        .get(19)
        .map(|byte| usize::from(byte & 0x0f))
        .ok_or_else(|| AsterError::internal_error("TOTP digest is shorter than 20 bytes"))?;
    let chunk = offset
        .checked_add(4)
        .and_then(|end| digest.get(offset..end))
        .and_then(|bytes| bytes.first_chunk::<4>())
        .ok_or_else(|| AsterError::internal_error("TOTP digest truncation out of range"))?;
    let binary = u32::from_be_bytes(*chunk) & 0x7fff_ffff;
    let modulus = 10_u32.pow(TOTP_DIGITS);
    let code = binary
        .checked_rem(modulus)
        .ok_or_else(|| AsterError::internal_error("TOTP modulus must be nonzero"))?;
    let width = u64_to_usize(u64::from(TOTP_DIGITS), "totp digits")?;
    Ok(format!("{code:0width$}"))
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};

    use super::*;

    #[test]
    fn rfc6238_sha1_test_vector_round_trips() {
        let secret = b"12345678901234567890";
        let timestamp = DateTime::<Utc>::from_timestamp(59, 0).unwrap();
        assert!(verify_code(secret, "287082", timestamp).unwrap());
        assert!(!verify_code(secret, "000000", timestamp).unwrap());
    }

    #[test]
    fn matching_step_reveals_consumed_window_for_replay_guard() {
        let secret = b"12345678901234567890";
        let timestamp = DateTime::<Utc>::from_timestamp(59, 0).unwrap();

        // 当前步与相邻窗口的码都能报告匹配的时间步
        assert_eq!(
            verify_code_matching_step(secret, "287082", timestamp).unwrap(),
            Some(1)
        );
        let previous_step_code =
            code_for_time(secret, DateTime::<Utc>::from_timestamp(29, 0).unwrap()).unwrap();
        assert_eq!(
            verify_code_matching_step(secret, &previous_step_code, timestamp).unwrap(),
            Some(0)
        );

        // 错误码没有匹配步
        assert_eq!(
            verify_code_matching_step(secret, "000000", timestamp).unwrap(),
            None
        );

        // 清理边界严格早于任何可接受窗口
        assert!(replay_guard_min_step(timestamp) <= 0);
    }
}
