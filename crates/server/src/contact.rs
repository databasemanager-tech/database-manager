//! The contact form on the landing page: one mail to the sales address. Public, so it is
//! limited per client and per sender address, and nothing the sender types reaches a header.

use axum::{Json, extract::State, http::StatusCode};
use serde::Deserialize;

use crate::{AppState, Error, auth::Ip, notify, signup::take_daily_mail};

#[derive(Deserialize)]
pub struct Request {
    first_name: String,
    last_name: String,
    email: String,
    #[serde(default)]
    company: String,
    country: String,
    #[serde(default)]
    phone: String,
}

/// Trimmed, 1..=max characters (0 allowed when `optional`), and no control characters, so a
/// value cannot add lines to the mail.
fn field(value: &str, max: usize, optional: bool, code: &'static str) -> Result<String, Error> {
    let value = value.trim();
    let empty = value.is_empty();
    if (empty && !optional) || value.chars().count() > max || value.chars().any(char::is_control) {
        return Err(Error::Invalid(code));
    }
    Ok(value.to_owned())
}

/// An international number as the form sends it: `+`, then 6 to 15 digits. Empty is allowed.
fn phone(value: &str) -> Result<String, Error> {
    let value = value.trim();
    let digits = value.strip_prefix('+').unwrap_or("");
    let ok = value.is_empty()
        || ((6..=15).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()));
    if ok {
        Ok(value.to_owned())
    } else {
        Err(Error::Invalid("contact_phone"))
    }
}

pub async fn send(
    State(app): State<AppState>,
    Ip(ip): Ip,
    Json(body): Json<Request>,
) -> Result<StatusCode, Error> {
    let Some(to) = app.config.sales_email.as_deref() else {
        return Err(Error::NotFound);
    };
    let first = field(&body.first_name, 80, false, "contact_first_name")?;
    let last = field(&body.last_name, 80, false, "contact_last_name")?;
    let email = field(&body.email, 254, false, "email")?.to_lowercase();
    if email.parse::<lettre::Address>().is_err() {
        return Err(Error::Invalid("email"));
    }
    let company = field(&body.company, 120, true, "contact_company")?;
    let country = field(&body.country, 80, false, "contact_country")?;
    let phone = phone(&body.phone)?;
    // Counted apart: a form anyone can fill must not use up an address's reset mails.
    let key = format!("contact:{email}");
    if !app.guard.attempt(&format!("contact|{ip}")) || !take_daily_mail(&app, &key).await? {
        return Err(Error::TooManyAttempts);
    }
    let text = format!(
        "First name: {first}\nLast name: {last}\nEmail: {email}\nCompany: {}\nCountry: {country}\nPhone: {}\n",
        if company.is_empty() { "-" } else { &company },
        if phone.is_empty() { "-" } else { &phone },
    );
    notify::mail(&app, to, &format!("Contact form: {first} {last}"), &text)
        .await
        .map_err(|_| Error::Invalid("contact_failed"))?;
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_are_trimmed_and_cannot_carry_line_breaks() {
        assert!(matches!(field("  Ada ", 10, false, "x"), Ok(v) if v == "Ada"));
        assert!(field("  ", 10, false, "x").is_err());
        assert!(matches!(field("", 10, true, "x"), Ok(v) if v.is_empty()));
        assert!(field("Ada\nBcc: a@b.c", 40, false, "x").is_err());
        assert!(field("12345678901", 10, false, "x").is_err());
    }

    #[test]
    fn a_phone_number_is_international_digits_or_empty() {
        assert!(matches!(phone(" +6281234567890 "), Ok(v) if v == "+6281234567890"));
        assert!(matches!(phone(""), Ok(v) if v.is_empty()));
        for bad in [
            "081234567890",
            "+12345",
            "+1234567890123456",
            "+62 812",
            "+62abc4567",
            "+62\n812345",
        ] {
            assert!(phone(bad).is_err(), "{bad}");
        }
    }
}
