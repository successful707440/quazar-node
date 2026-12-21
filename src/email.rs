use std::time::Duration;

use lettre::message::header::ContentType;
use lettre::message::Mailbox;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message, SmtpTransport, Transport};
use tokio::time::timeout;

#[derive(Debug, Clone)]
pub struct SmtpConfig {
    pub user: String,
    pub app_password: String,
    pub from_name: String,
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

impl SmtpConfig {
    pub fn from_env() -> Option<Self> {
        let user = env_nonempty("GMAIL_USER")
            .or_else(|| env_nonempty("SMTP_USERNAME"))
            .or_else(|| env_nonempty("SMTP_FROM"))?;
        let from_name = env_nonempty("GMAIL_FROM_NAME")
            .or_else(|| env_nonempty("SMTP_FROM_NAME"))
            .unwrap_or_else(|| "Квазар".to_string());
        let app_password = env_nonempty("GMAIL_APP_PASSWORD")
            .or_else(|| env_nonempty("SMTP_PASSWORD"))
            .unwrap_or_default();
        if app_password.is_empty() && !crate::gmail_oauth::is_connected() {
            return None;
        }
        Some(Self {
            user,
            app_password,
            from_name,
        })
    }
}

async fn send_via_oauth(
    config: &SmtpConfig,
    to_email: &str,
    subject: &str,
    body: &str,
) -> Result<(), String> {
    crate::gmail_oauth::send_text(&config.from_name, &config.user, to_email, subject, body).await
}

fn send_verification_code_blocking(
    config: &SmtpConfig,
    to_email: &str,
    code: &str,
) -> Result<(), String> {
    let body = format!(
        "Здравствуйте!\n\n\
         Ваш код подтверждения регистрации в Квазаре: {code}\n\n\
         Код действителен 10 минут.\n\n\
         С уважением,\n\
         {from_name}\n\
         {from_email}\n\n\
         Если вы не запрашивали регистрацию — проигнорируйте это письмо.",
        from_name = config.from_name,
        from_email = config.user,
    );

    let from_mailbox: Mailbox = Mailbox::new(
        Some(config.from_name.clone()),
        config
            .user
            .parse()
            .map_err(|e| format!("invalid from address: {e}"))?,
    );

    let email = Message::builder()
        .from(from_mailbox)
        .to(to_email
            .parse()
            .map_err(|e| format!("invalid recipient address: {e}"))?)
        .subject("Код подтверждения регистрации в Квазаре")
        .header(ContentType::TEXT_PLAIN)
        .body(body)
        .map_err(|e| format!("failed to build email: {e}"))?;

    let creds = Credentials::new(config.user.clone(), config.app_password.clone());

    let mailer = SmtpTransport::starttls_relay("smtp.gmail.com")
        .map_err(|e| format!("SMTP relay error: {e}"))?
        .port(587)
        .credentials(creds)
        .timeout(Some(Duration::from_secs(20)))
        .build();

    mailer
        .send(&email)
        .map_err(|e| format!("failed to send email: {e}"))?;

    Ok(())
}

pub async fn send_verification_code(
    config: &SmtpConfig,
    to_email: &str,
    code: &str,
) -> Result<(), String> {
    let body = format!(
        "Здравствуйте!\n\n\
         Ваш код подтверждения регистрации в Квазаре: {code}\n\n\
         Код действителен 10 минут.\n\n\
         С уважением,\n\
         {from_name}\n\
         {from_email}\n\n\
         Если вы не запрашивали регистрацию — проигнорируйте это письмо.",
        from_name = config.from_name,
        from_email = config.user,
    );
    if crate::gmail_oauth::is_connected() {
        return timeout(
            Duration::from_secs(25),
            send_via_oauth(config, to_email, "Код подтверждения регистрации в Квазаре", &body),
        )
        .await
        .map_err(|_| "Отправка письма через Google истекла по времени".to_string())?;
    }

    let config = config.clone();
    let to_email = to_email.to_string();
    let code = code.to_string();

    let result = timeout(
        Duration::from_secs(25),
        tokio::task::spawn_blocking(move || {
            send_verification_code_blocking(&config, &to_email, &code)
        }),
    )
    .await
    .map_err(|_| "SMTP send timed out (check network or Gmail app password)".to_string())?
    .map_err(|e| format!("SMTP task failed: {e}"))?;

    result
}

fn send_citizenship_application_blocking(
    config: &SmtpConfig,
    to_email: &str,
    name: &str,
    applicant_email: &str,
    reason: &str,
) -> Result<(), String> {
    let body = format!(
        "--- НОВАЯ ЗАЯВКА НА ГРАЖДАНСТВО КВАЗАРА ---\n\
         Имя: {name}\n\
         Email: {email}\n\
         Полезность: {reason}\n\
         --- КОНЕЦ ЗАЯВКИ ---",
        email = applicant_email,
    );

    let from_mailbox: Mailbox = Mailbox::new(
        Some(config.from_name.clone()),
        config
            .user
            .parse()
            .map_err(|e| format!("invalid from address: {e}"))?,
    );

    let email = Message::builder()
        .from(from_mailbox)
        .to(to_email
            .parse()
            .map_err(|e| format!("invalid recipient address: {e}"))?)
        .subject("Новая заявка на гражданство Квазара")
        .header(ContentType::TEXT_PLAIN)
        .body(body)
        .map_err(|e| format!("failed to build email: {e}"))?;

    let creds = Credentials::new(config.user.clone(), config.app_password.clone());

    let mailer = SmtpTransport::starttls_relay("smtp.gmail.com")
        .map_err(|e| format!("SMTP relay error: {e}"))?
        .port(587)
        .credentials(creds)
        .timeout(Some(Duration::from_secs(20)))
        .build();

    mailer
        .send(&email)
        .map_err(|e| format!("failed to send email: {e}"))?;

    Ok(())
}

pub async fn send_citizenship_application(
    config: &SmtpConfig,
    to_email: &str,
    name: &str,
    applicant_email: &str,
    reason: &str,
) -> Result<(), String> {
    let config = config.clone();
    let to_email = to_email.to_string();
    let name = name.to_string();
    let applicant_email = applicant_email.to_string();
    let reason = reason.to_string();

    if crate::gmail_oauth::is_connected() {
        let body = format!(
            "--- НОВАЯ ЗАЯВКА НА ГРАЖДАНСТВО КВАЗАРА ---\n\
             Имя: {name}\n\
             Email: {email}\n\
             Полезность: {reason}\n\
             --- КОНЕЦ ЗАЯВКИ ---",
            email = applicant_email,
        );
        return timeout(
            Duration::from_secs(25),
            send_via_oauth(
                &config,
                &to_email,
                "Новая заявка на гражданство Квазара",
                &body,
            ),
        )
        .await
        .map_err(|_| "Отправка письма через Google истекла по времени".to_string())?;
    }

    timeout(
        Duration::from_secs(25),
        tokio::task::spawn_blocking(move || {
            send_citizenship_application_blocking(
                &config,
                &to_email,
                &name,
                &applicant_email,
                &reason,
            )
        }),
    )
    .await
    .map_err(|_| "SMTP send timed out (check network or Gmail app password)".to_string())?
    .map_err(|e| format!("SMTP task failed: {e}"))?
}
