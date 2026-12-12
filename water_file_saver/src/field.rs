//! form_handler.rs
//!
//! `FormValidator` for `water_http`: files (via `FileSavingRole`) AND text
//! fields with validation (email, length, number, ...), in one struct.
//! Error messages are available in English AND Arabic (`Lang`), and every
//! error can be customised per field / per rule.
//!
//! ```ignore
//! let form = FormValidator::new()
//!     .file(FileSavingRole::builder("avatar").images().sub_dir("avatars").required().max_mb(5))
//!     .field(
//!         FormField::builder("email")
//!             .label_ar("البريد الإلكتروني")
//!             .required().email().max_len(120)
//!             // custom message for ONE specific error (en, ar)
//!             .message_for(ErrorKind::Email, ("Please enter a real email", "الرجاء إدخال بريد صحيح")),
//!     )
//!     .field(
//!         FormField::builder("age")
//!             .label_ar("العمر")
//!             .integer().range(13.0, 120.0),
//!     )
//!     .shared();
//!
//! // inside the multipart handler:
//! form.validate_mp(&mut context).await.ok();
//!
//! // pick the language from the request (or just use Lang::Ar)
//! let lang = Lang::from_accept_language(accept_language_header);
//!
//! match form.validate() {
//!     Ok(data) => { /* data.get("email") ... */ }
//!     Err(errors) => {
//!         form.rollback().await;
//!         // first error only, as Option<&str>
//!         if let Some(msg) = errors.first(lang) {
//!             return respond_bad_request(msg);
//!         }
//!     }
//! }
//!
//! // or: "give me the first error, None means everything is good"
//! if let Some(msg) = form.first_error(Lang::Ar) {
//!     form.rollback().await;
//!     return respond_bad_request(&msg);
//! }
//! ```
//!
//! Message templates may use these placeholders:
//! `{field}` (label or name), `{n}`, `{min}`, `{max}`, `{options}`.
//!
//! Notes
//! * A part whose name matches a file role is saved to disk; any other part is
//!   treated as a text field and buffered in memory (capped per field).
//! * If the same text field is sent twice, the last value wins.
//! * Nothing here holds a `RefCell` borrow across an `.await`.
//! * Errors come out in a stable order: declared text fields (declaration
//!   order) first, then file errors.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::str::FromStr;
use water_http::http::request::MultiPartFormDataField;
use water_http::server::HttpContext;
use crate::saver::{
    rollback, save_files, FileSavingRole, FileSavingRoles, SavedFile, SharedRoles,
};

/// Max bytes buffered for a text field unless `.max_bytes(..)` is set.
pub const DEFAULT_MAX_TEXT_BYTES: usize = 64 * 1024;

pub type SharedValidator = Rc<FormValidator>;

// ════════════════════════ Language & Text ════════════════════════

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Lang {
    #[default]
    En,
    Ar,
}

impl Lang {
    /// "ar", "ar-IQ", "AR" -> Ar ; "en", "en-US" -> En ; anything else -> None
    pub fn from_tag(tag: &str) -> Option<Lang> {
        let t = tag.trim().to_ascii_lowercase();
        if t == "ar" || t.starts_with("ar-") || t.starts_with("ar_") {
            Some(Lang::Ar)
        } else if t == "en" || t.starts_with("en-") || t.starts_with("en_") {
            Some(Lang::En)
        } else {
            None
        }
    }

    /// Reads an `Accept-Language` header value, e.g. "ar-IQ,ar;q=0.9,en;q=0.8".
    /// The first supported language wins; default is English.
    pub fn from_accept_language(header: &str) -> Lang {
        for part in header.split(',') {
            let tag = part.split(';').next().unwrap_or("");
            if let Some(l) = Lang::from_tag(tag) {
                return l;
            }
        }
        Lang::En
    }
}

/// A message in both languages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Text {
    pub en: String,
    pub ar: String,
}

impl Text {
    pub fn new(en: impl Into<String>, ar: impl Into<String>) -> Self {
        Self { en: en.into(), ar: ar.into() }
    }

    /// Same text for both languages.
    pub fn both(s: impl Into<String>) -> Self {
        let s = s.into();
        Self { en: s.clone(), ar: s }
    }

    pub fn get(&self, lang: Lang) -> &str {
        match lang {
            Lang::En => &self.en,
            Lang::Ar => &self.ar,
        }
    }
}

impl From<&str> for Text {
    fn from(s: &str) -> Self { Text::both(s) }
}
impl From<String> for Text {
    fn from(s: String) -> Self { Text::both(s) }
}
impl<A: Into<String>, B: Into<String>> From<(A, B)> for Text {
    /// `(english, arabic)`
    fn from((en, ar): (A, B)) -> Self { Text::new(en, ar) }
}

// ════════════════════════ Error kinds & default messages ════════════════════════

/// Identifies an error so you can override its message with `.message_for(..)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    Required,
    MinLen,
    MaxLen,
    Email,
    Url,
    Phone,
    Integer,
    Number,
    Range,
    Alpha,
    Alphanumeric,
    Bool,
    Date,
    Uuid,
    OneOf,
    /// field exceeded its `max_bytes`
    TooLarge,
    InvalidUtf8,
    /// errors returned by `.custom(..)` rules
    Custom,
}

/// Built-in default message templates (English, Arabic).
pub fn default_text(kind: ErrorKind) -> Text {
    use ErrorKind::*;
    let (en, ar) = match kind {
        Required => ("'{field}' is required", "الحقل {field} مطلوب"),
        MinLen => (
            "'{field}' must be at least {n} characters",
            "يجب أن يحتوي الحقل {field} على {n} أحرف على الأقل",
        ),
        MaxLen => (
            "'{field}' must be at most {n} characters",
            "يجب ألا يتجاوز الحقل {field} {n} حرفاً",
        ),
        Email => (
            "'{field}' must be a valid email address",
            "يجب أن يكون الحقل {field} بريداً إلكترونياً صحيحاً",
        ),
        Url => (
            "'{field}' must be a valid http(s) URL",
            "يجب أن يكون الحقل {field} رابطاً صحيحاً (http أو https)",
        ),
        Phone => (
            "'{field}' must be a valid phone number",
            "يجب أن يكون الحقل {field} رقم هاتف صحيحاً",
        ),
        Integer => (
            "'{field}' must be an integer",
            "يجب أن يكون الحقل {field} رقماً صحيحاً",
        ),
        Number => (
            "'{field}' must be a number",
            "يجب أن يكون الحقل {field} رقماً",
        ),
        Range => (
            "'{field}' must be between {min} and {max}",
            "يجب أن تكون قيمة الحقل {field} بين {min} و {max}",
        ),
        Alpha => (
            "'{field}' must be letters only",
            "يجب أن يحتوي الحقل {field} على أحرف فقط",
        ),
        Alphanumeric => (
            "'{field}' must be letters and digits only",
            "يجب أن يحتوي الحقل {field} على أحرف وأرقام فقط",
        ),
        Bool => (
            "'{field}' must be a boolean",
            "يجب أن يكون الحقل {field} قيمة منطقية (نعم أو لا)",
        ),
        Date => (
            "'{field}' must be a date in YYYY-MM-DD format",
            "يجب أن يكون الحقل {field} تاريخاً بصيغة YYYY-MM-DD",
        ),
        Uuid => (
            "'{field}' must be a valid UUID",
            "يجب أن يكون الحقل {field} معرّف UUID صحيحاً",
        ),
        OneOf => (
            "'{field}' must be one of: {options}",
            "يجب أن يكون الحقل {field} أحد القيم التالية: {options}",
        ),
        TooLarge => (
            "'{field}' is too large: max {n} bytes",
            "حجم الحقل {field} كبير جداً (الحد الأقصى {n} بايت)",
        ),
        InvalidUtf8 => (
            "'{field}' is not valid UTF-8 text",
            "الحقل {field} ليس نصاً صالحاً (UTF-8)",
        ),
        Custom => ("'{field}' is invalid", "الحقل {field} غير صالح"),
    };
    Text::new(en, ar)
}

/// Default text for a missing required file.
pub fn file_missing_text() -> Text {
    Text::new("required file '{field}' is missing", "الملف {field} مطلوب")
}

fn fill(tpl: &str, field: &str, params: &[(&str, String)]) -> String {
    let mut s = tpl.replace("{field}", field);
    for (k, v) in params {
        s = s.replace(&format!("{{{k}}}"), v);
    }
    s
}

// ════════════════════════ FormErrors ════════════════════════

/// Validation errors, in a stable order. Each message is stored in both
/// languages; pick one when reading.
#[derive(Clone, Debug, Default)]
pub struct FormErrors {
    items: Vec<(String, Vec<Text>)>,
}

impl FormErrors {
    pub fn new() -> Self { Self::default() }

    pub fn push(&mut self, field: &str, msg: Text) {
        if let Some((_, list)) = self.items.iter_mut().find(|(k, _)| k == field) {
            list.push(msg);
        } else {
            self.items.push((field.to_string(), vec![msg]));
        }
    }

    pub fn push_many(&mut self, field: &str, msgs: Vec<Text>) {
        for m in msgs {
            self.push(field, m);
        }
    }

    pub fn is_empty(&self) -> bool { self.items.is_empty() }

    /// Number of fields with errors.
    pub fn len(&self) -> usize { self.items.len() }

    pub fn contains_key(&self, field: &str) -> bool {
        self.items.iter().any(|(k, _)| k == field)
    }

    /// The FIRST error message in the requested language.
    /// `None` means there are no errors (everything is good).
    pub fn first(&self, lang: Lang) -> Option<&str> {
        self.items
            .iter()
            .flat_map(|(_, v)| v.iter())
            .next()
            .map(|t| t.get(lang))
    }

    /// First error of one specific field.
    pub fn first_for(&self, field: &str, lang: Lang) -> Option<&str> {
        self.items
            .iter()
            .find(|(k, _)| k == field)
            .and_then(|(_, v)| v.first())
            .map(|t| t.get(lang))
    }

    /// All messages of one field.
    pub fn get(&self, field: &str, lang: Lang) -> Vec<&str> {
        self.items
            .iter()
            .find(|(k, _)| k == field)
            .map(|(_, v)| v.iter().map(|t| t.get(lang)).collect())
            .unwrap_or_default()
    }

    /// (field, messages) in order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &[Text])> {
        self.items.iter().map(|(k, v)| (k.as_str(), v.as_slice()))
    }

    /// All messages in order.
    pub fn to_list(&self, lang: Lang) -> Vec<String> {
        self.items
            .iter()
            .flat_map(|(_, v)| v.iter().map(|t| t.get(lang).to_string()))
            .collect()
    }

    /// "field: message" strings in order.
    pub fn to_pairs(&self, lang: Lang) -> Vec<String> {
        self.items
            .iter()
            .flat_map(|(k, v)| v.iter().map(move |t| format!("{k}: {}", t.get(lang))))
            .collect()
    }

    /// field -> messages, handy for building a JSON response.
    pub fn to_map(&self, lang: Lang) -> HashMap<String, Vec<String>> {
        self.items
            .iter()
            .map(|(k, v)| (k.clone(), v.iter().map(|t| t.get(lang).to_string()).collect()))
            .collect()
    }
}

// ════════════════════════ Rules ════════════════════════

#[derive(Clone)]
pub enum Rule {
    MinLen(usize),
    MaxLen(usize),
    Email,
    Url,
    Phone,
    Integer,
    Number,
    Range(f64, f64),
    Alpha,
    Alphanumeric,
    Bool,
    /// YYYY-MM-DD
    Date,
    Uuid,
    OneOf(Vec<String>),
    /// Your own check. Return `Err(text)` to fail.
    Custom(Rc<dyn Fn(&str) -> Result<(), Text>>),
}

/// Why a rule failed (turned into a localized message by the field).
pub struct RuleFail {
    kind: ErrorKind,
    params: Vec<(&'static str, String)>,
    text: Option<Text>,
}

impl RuleFail {
    fn new(kind: ErrorKind) -> Self {
        Self { kind, params: Vec::new(), text: None }
    }
    fn with(mut self, k: &'static str, v: impl ToString) -> Self {
        self.params.push((k, v.to_string()));
        self
    }
}

impl Rule {
    fn check(&self, v: &str) -> Result<(), RuleFail> {
        use ErrorKind as K;
        match self {
            Rule::MinLen(n) => {
                if v.chars().count() < *n {
                    return Err(RuleFail::new(K::MinLen).with("n", n));
                }
            }
            Rule::MaxLen(n) => {
                if v.chars().count() > *n {
                    return Err(RuleFail::new(K::MaxLen).with("n", n));
                }
            }
            Rule::Email => if !is_email(v) { return Err(RuleFail::new(K::Email)); },
            Rule::Url => if !is_url(v) { return Err(RuleFail::new(K::Url)); },
            Rule::Phone => if !is_phone(v) { return Err(RuleFail::new(K::Phone)); },
            Rule::Integer => if v.parse::<i64>().is_err() { return Err(RuleFail::new(K::Integer)); },
            Rule::Number => match v.parse::<f64>() {
                Ok(n) if n.is_finite() => {}
                _ => return Err(RuleFail::new(K::Number)),
            },
            Rule::Range(lo, hi) => match v.parse::<f64>() {
                Ok(n) if n >= *lo && n <= *hi => {}
                Ok(_) => return Err(RuleFail::new(K::Range).with("min", lo).with("max", hi)),
                Err(_) => return Err(RuleFail::new(K::Number)),
            },
            Rule::Alpha => {
                if !v.chars().all(|c| c.is_alphabetic()) { return Err(RuleFail::new(K::Alpha)); }
            }
            Rule::Alphanumeric => {
                if !v.chars().all(|c| c.is_alphanumeric()) { return Err(RuleFail::new(K::Alphanumeric)); }
            }
            Rule::Bool => {
                let l = v.to_ascii_lowercase();
                if !matches!(l.as_str(), "true" | "false" | "1" | "0" | "on" | "off" | "yes" | "no") {
                    return Err(RuleFail::new(K::Bool));
                }
            }
            Rule::Date => if !is_date(v) { return Err(RuleFail::new(K::Date)); },
            Rule::Uuid => if !is_uuid(v) { return Err(RuleFail::new(K::Uuid)); },
            Rule::OneOf(options) => {
                if !options.iter().any(|o| o == v) {
                    return Err(RuleFail::new(K::OneOf).with("options", options.join(", ")));
                }
            }
            Rule::Custom(f) => {
                if let Err(t) = f(v) {
                    let mut fail = RuleFail::new(K::Custom);
                    fail.text = Some(t);
                    return Err(fail);
                }
            }
        }
        Ok(())
    }
}

// ════════════════════════ FormField ════════════════════════

#[derive(Clone)]
pub struct FormField {
    name: String,
    required: bool,
    trim: bool,
    max_bytes: usize,
    rules: Vec<Rule>,
    /// Replaces ALL error messages of this field.
    message: Option<Text>,
    /// Replaces the message of one specific error kind.
    messages: HashMap<ErrorKind, Text>,
    label_en: Option<String>,
    label_ar: Option<String>,
}

impl FormField {
    pub fn builder(name: impl Into<String>) -> FormFieldBuilder {
        FormFieldBuilder {
            f: FormField {
                name: name.into(),
                required: false,
                trim: true,
                max_bytes: DEFAULT_MAX_TEXT_BYTES,
                rules: Vec::new(),
                message: None,
                messages: HashMap::new(),
                label_en: None,
                label_ar: None,
            },
        }
    }

    pub fn name(&self) -> &str { &self.name }

    /// Build the localized message for an error of this field.
    /// Priority: field-wide message > per-kind message > custom-rule text > default.
    fn render(&self, kind: ErrorKind, params: &[(&str, String)], custom: Option<&Text>) -> Text {
        let tpl = if let Some(m) = &self.message {
            m.clone()
        } else if let Some(m) = self.messages.get(&kind) {
            m.clone()
        } else if let Some(c) = custom {
            c.clone()
        } else {
            default_text(kind)
        };
        let en_label = self.label_en.as_deref().unwrap_or(&self.name);
        let ar_label = self.label_ar.as_deref().unwrap_or(&self.name);
        Text {
            en: fill(&tpl.en, en_label, params),
            ar: fill(&tpl.ar, ar_label, params),
        }
    }
}

impl From<&str> for FormField {
    fn from(n: &str) -> Self { FormField::builder(n).build() }
}
impl From<FormFieldBuilder> for FormField {
    fn from(b: FormFieldBuilder) -> Self { b.build() }
}

#[derive(Clone)]
pub struct FormFieldBuilder {
    f: FormField,
}

impl FormFieldBuilder {
    fn rule(mut self, r: Rule) -> Self { self.f.rules.push(r); self }

    pub fn required(mut self) -> Self { self.f.required = true; self }
    pub fn optional(mut self) -> Self { self.f.required = false; self }
    /// Trim whitespace around the value (default: true).
    pub fn trim(mut self, trim: bool) -> Self { self.f.trim = trim; self }
    /// Max raw bytes accepted for this field (default 64 KB).
    pub fn max_bytes(mut self, n: usize) -> Self { self.f.max_bytes = n; self }

    /// Display name used for `{field}` in both languages.
    pub fn label(mut self, l: impl Into<String>) -> Self {
        let l = l.into();
        self.f.label_en = Some(l.clone());
        self.f.label_ar = Some(l);
        self
    }
    /// Display name used for `{field}` in English messages.
    pub fn label_en(mut self, l: impl Into<String>) -> Self { self.f.label_en = Some(l.into()); self }
    /// Display name used for `{field}` in Arabic messages (e.g. "العمر").
    pub fn label_ar(mut self, l: impl Into<String>) -> Self { self.f.label_ar = Some(l.into()); self }

    /// Replace ALL error messages of this field with one message.
    /// `"text"` = same for both languages, `("english", "عربي")` = per language.
    pub fn message(mut self, m: impl Into<Text>) -> Self { self.f.message = Some(m.into()); self }

    /// Replace the message of ONE specific error kind, e.g.
    /// `.message_for(ErrorKind::Required, ("Name is needed", "الاسم مطلوب"))`.
    pub fn message_for(mut self, kind: ErrorKind, m: impl Into<Text>) -> Self {
        self.f.messages.insert(kind, m.into());
        self
    }

    pub fn min_len(self, n: usize) -> Self { self.rule(Rule::MinLen(n)) }
    pub fn max_len(self, n: usize) -> Self { self.rule(Rule::MaxLen(n)) }
    pub fn email(self) -> Self { self.rule(Rule::Email) }
    pub fn url(self) -> Self { self.rule(Rule::Url) }
    pub fn phone(self) -> Self { self.rule(Rule::Phone) }
    pub fn integer(self) -> Self { self.rule(Rule::Integer) }
    pub fn number(self) -> Self { self.rule(Rule::Number) }
    pub fn range(self, min: f64, max: f64) -> Self { self.rule(Rule::Range(min, max)) }
    pub fn alpha(self) -> Self { self.rule(Rule::Alpha) }
    pub fn alphanumeric(self) -> Self { self.rule(Rule::Alphanumeric) }
    pub fn boolean(self) -> Self { self.rule(Rule::Bool) }
    pub fn date(self) -> Self { self.rule(Rule::Date) }
    pub fn uuid(self) -> Self { self.rule(Rule::Uuid) }

    pub fn one_of<I, S>(self, options: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.rule(Rule::OneOf(options.into_iter().map(Into::into).collect()))
    }

    /// Custom rule with one message for both languages.
    /// The message may contain `{field}`.
    pub fn custom<F>(self, f: F) -> Self
    where
        F: Fn(&str) -> Result<(), String> + 'static,
    {
        self.rule(Rule::Custom(Rc::new(move |v| f(v).map_err(Text::both))))
    }

    /// Custom rule that returns a message per language.
    pub fn custom_i18n<F>(self, f: F) -> Self
    where
        F: Fn(&str) -> Result<(), Text> + 'static,
    {
        self.rule(Rule::Custom(Rc::new(f)))
    }

    pub fn build(self) -> FormField { self.f }
}

// ════════════════════════ FormValidator ════════════════════════

#[derive(Default)]
struct TextState {
    raw: HashMap<String, Vec<u8>>,
    /// parts that received their last chunk
    finished: HashSet<String>,
    /// fields that exceeded their byte cap
    overflow: HashSet<String>,
}

pub struct FormValidator {
    files: SharedRoles,
    fields: Vec<FormField>,
    text: RefCell<TextState>,
    /// Buffer unknown (undeclared) text fields too. Default: false (ignored).
    accept_unknown: bool,
    /// Message for a missing required file (placeholder: `{field}`).
    file_missing: Text,
}

impl FormValidator {
    pub fn new() -> Self {
        Self {
            files: FileSavingRoles::new().shared(),
            fields: Vec::new(),
            text: RefCell::new(TextState::default()),
            accept_unknown: false,
            file_missing: file_missing_text(),
        }
    }

    pub async fn validate_context<'a,'context, const H: usize, const Q: usize>(
        self: &Rc<Self>, // borrow the Rc so you can still call validate() afterwards
        context: &'a mut HttpContext<'context, data_holder::MainDataHolder, H, Q>,
    ) -> Result<(), ()> {
        let this = Rc::clone(self); // owned handle, 'static

        context
            .get_body_as_multipart_ef(move |f, d, l| {
                let this = Rc::clone(&this); // fresh handle for each chunk's future
                Ok(Some(Box::pin(async move {
                    this.handle(f, d, l).await;
                    Ok(())
                })))
            })
            .await
    }

    /// Add a file role (role, builder or &str).
    pub fn file(self, role: impl Into<FileSavingRole>) -> Self {
        self.files.borrow_mut().add(role);
        self
    }

    /// Add a text field rule (FormField, builder or &str).
    pub fn field(mut self, field: impl Into<FormField>) -> Self {
        self.fields.push(field.into());
        self
    }

    /// Also keep text fields that were not declared (no validation applied).
    pub fn accept_unknown(mut self, yes: bool) -> Self {
        self.accept_unknown = yes;
        self
    }

    /// Custom message for a missing required file, e.g.
    /// `.file_missing_message(("Upload your {field}", "الرجاء رفع الملف {field}"))`.
    pub fn file_missing_message(mut self, m: impl Into<Text>) -> Self {
        self.file_missing = m.into();
        self
    }

    pub fn shared(self) -> SharedValidator { Rc::new(self) }

    /// The underlying file roles, if you need lower-level access.
    pub fn files(&self) -> &SharedRoles { &self.files }

    fn rule_for(&self, name: &str) -> Option<&FormField> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// Call this for every multipart part / chunk.
    pub async fn handle(&self, field: &MultiPartFormDataField<'_>, data: &[u8], last_chunk: bool) {
        let Some(name) = field.content_disposition_name() else { return };
        let name = name.to_string();

        // File part -> disk (no borrow held while awaiting)
        let is_file = self.files.borrow().contains(&name);
        if is_file {
            save_files(field, data, &self.files, last_chunk).await;
            return;
        }

        self.push_text(&name, data, last_chunk);
    }

    fn push_text(&self, name: &str, data: &[u8], last_chunk: bool) {
        let cap = match self.rule_for(name) {
            Some(f) => f.max_bytes,
            None if self.accept_unknown => DEFAULT_MAX_TEXT_BYTES,
            None => return,
        };

        let mut st = self.text.borrow_mut();

        // a new part with the same name after a finished one: last value wins
        if st.finished.remove(name) {
            st.raw.remove(name);
            st.overflow.remove(name);
        }

        if !st.overflow.contains(name) {
            let buf = st.raw.entry(name.to_string()).or_default();
            if buf.len() + data.len() > cap {
                buf.clear();
                st.overflow.insert(name.to_string());
            } else {
                buf.extend_from_slice(data);
            }
        }

        if last_chunk {
            st.finished.insert(name.to_string());
        }
    }

    /// Value of a text field as received (trimmed if the field says so).
    /// Handy before `validate()`.
    pub fn value_of(&self, name: &str) -> Option<String> {
        let st = self.text.borrow();
        let bytes = st.raw.get(name)?;
        let s = String::from_utf8(bytes.clone()).ok()?;
        let trim = self.rule_for(name).map(|f| f.trim).unwrap_or(true);
        Some(if trim { s.trim().to_string() } else { s })
    }

    pub fn file_path(&self,name:&str)->Option<String> {
        let files = self.files.borrow();
       let f =  files.get(name)?;
        f.saved_file_name()
    }

    /// Check text fields AND files. Ok(data) or Err(errors).
    pub fn validate(&self) -> Result<FormData, FormErrors> {
        let mut errors = FormErrors::new();
        let mut values: HashMap<String, String> = HashMap::new();

        // ---- text fields ----
        {
            let st = self.text.borrow();

            for f in &self.fields {
                let result = if st.overflow.contains(&f.name) {
                    Err(vec![f.render(
                        ErrorKind::TooLarge,
                        &[("n", f.max_bytes.to_string())],
                        None,
                    )])
                } else {
                    check_field(f, st.raw.get(&f.name).map(|v| v.as_slice()))
                };
                match result {
                    Ok(Some(v)) => { values.insert(f.name.clone(), v); }
                    Ok(None) => {}
                    Err(msgs) => errors.push_many(&f.name, msgs),
                }
            }

            if self.accept_unknown {
                for (k, bytes) in &st.raw {
                    if self.rule_for(k).is_none() && !st.overflow.contains(k) {
                        if let Ok(s) = String::from_utf8(bytes.clone()) {
                            values.insert(k.clone(), s.trim().to_string());
                        }
                    }
                }
            }
        }

        // ---- files ----
        // NOTE: errors produced by the saver itself are plain strings, so they
        // are the same in both languages.
        let files = self.files.borrow();
        for (field, msg) in files.errors() {
            errors.push(&field, Text::both(msg));
        }
        for field in files.missing_required() {
            let t = &self.file_missing;
            errors.push(
                &field,
                Text {
                    en: fill(&t.en, &field, &[]),
                    ar: fill(&t.ar, &field, &[]),
                },
            );
        }

        if errors.is_empty() {
            Ok(FormData { values, files: files.saved_files() })
        } else {
            Err(errors)
        }
    }

    /// Validate and return ONLY the first error message.
    /// `Some(msg)` -> return that message to the client.
    /// `None`      -> everything is valid (call `validate()` to get the data).
    pub fn first_error(&self, lang: Lang) -> Option<String> {
        match self.validate() {
            Ok(_) => None,
            Err(e) => e.first(lang).map(|s| s.to_string()),
        }
    }

    /// Delete every saved/partial file and forget all state.
    pub async fn rollback(&self) {
        rollback(&self.files).await;
        *self.text.borrow_mut() = TextState::default();
    }

    /// Forget runtime state (does not delete files). For reuse of the same form.
    pub fn reset(&self) {
        self.files.borrow_mut().reset();
        *self.text.borrow_mut() = TextState::default();
    }

    // ---------- values that come from YOU (not from the multipart body) ----------

    /// Set a value manually. It goes through the same rules in `validate()`.
    /// Replaces any previous value of that name. Size cap is not applied
    /// (you are trusted); undeclared names are only returned with `accept_unknown(true)`.
    pub fn set_value(&self, name: &str, value: impl AsRef<[u8]>) {
        let mut st = self.text.borrow_mut();
        st.overflow.remove(name);
        st.finished.insert(name.to_string());
        st.raw.insert(name.to_string(), value.as_ref().to_vec());
    }

    /// Set many values at once: `form.set_values([("email", "a@b.com"), ("age", "20")])`.
    pub fn set_values<I, K, V>(&self, values: I)
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<[u8]>,
    {
        for (k, v) in values {
            self.set_value(k.as_ref(), v);
        }
    }

    /// One-shot: set the given values, then validate everything
    /// (these values + whatever the multipart body already provided).
    pub fn validate_map<I, K, V>(&self, values: I) -> Result<FormData, FormErrors>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<[u8]>,
    {
        self.set_values(values);
        self.validate()
    }

    /// Validate ONE value against the rules declared for `name`, without storing it.
    /// Ok(cleaned value) or Err(messages in both languages).
    /// Undeclared names pass unchanged.
    pub fn validate_value(&self, name: &str, value: &str) -> Result<String, Vec<Text>> {
        match self.rule_for(name) {
            None => Ok(value.to_string()),
            Some(f) => check_field(f, Some(value.as_bytes())).map(|v| v.unwrap_or_default()),
        }
    }
}

impl Default for FormValidator {
    fn default() -> Self { Self::new() }
}

// ════════════════════════ FormData (validated result) ════════════════════════

#[derive(Debug, Clone)]
pub struct FormData {
    values: HashMap<String, String>,
    files: Vec<SavedFile>,
}

impl FormData {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(|s| s.as_str())
    }

    pub fn get_or<'a>(&'a self, name: &str, default: &'a str) -> &'a str {
        self.get(name).unwrap_or(default)
    }

    /// Parse into any `FromStr` type: `data.parse::<u32>("age")`.
    pub fn parse<T: FromStr>(&self, name: &str) -> Option<T> {
        self.get(name).and_then(|v| v.parse().ok())
    }

    /// Accepts true/false/1/0/on/off/yes/no.
    pub fn bool(&self, name: &str) -> Option<bool> {
        match self.get(name)?.to_ascii_lowercase().as_str() {
            "true" | "1" | "on" | "yes" => Some(true),
            "false" | "0" | "off" | "no" => Some(false),
            _ => None,
        }
    }

    pub fn values(&self) -> &HashMap<String, String> { &self.values }
    pub fn files(&self) -> &[SavedFile] { &self.files }

    pub fn file(&self, field_name: &str) -> Option<&SavedFile> {
        self.files.iter().find(|f| f.field_name == field_name)
    }

    /// Saved path as a String with `/` separators (handy for a database).
    pub fn file_path(&self, field_name: &str) -> Option<String> {
        self.file(field_name)
            .map(|f| f.path.to_string_lossy().replace('\\', "/"))
    }
}

// ════════════════════════ Field checking ════════════════════════

/// Runs trim / required / rules on one raw value.
/// Ok(Some(v)) = valid value, Ok(None) = absent optional, Err = messages.
fn check_field(f: &FormField, raw: Option<&[u8]>) -> Result<Option<String>, Vec<Text>> {
    let mut msgs: Vec<Text> = Vec::new();

    let value = match raw {
        None => None,
        Some(bytes) => match std::str::from_utf8(bytes) {
            Ok(s) => Some(if f.trim { s.trim().to_string() } else { s.to_string() }),
            Err(_) => {
                msgs.push(f.render(ErrorKind::InvalidUtf8, &[], None));
                None
            }
        },
    };

    let mut ok_value = None;
    match value {
        Some(v) if !v.is_empty() => {
            for r in &f.rules {
                if let Err(e) = r.check(&v) {
                    msgs.push(f.render(e.kind, &e.params, e.text.as_ref()));
                }
            }
            if msgs.is_empty() {
                ok_value = Some(v);
            }
        }
        _ => {
            if f.required && msgs.is_empty() {
                msgs.push(f.render(ErrorKind::Required, &[], None));
            }
        }
    }

    if msgs.is_empty() {
        Ok(ok_value)
    } else {
        // a field-wide custom message replaces everything, so keep only one copy
        if f.message.is_some() {
            msgs.truncate(1);
        }
        Err(msgs)
    }
}

// ════════════════════════ Validators ════════════════════════

pub fn is_email(s: &str) -> bool {
    if s.len() > 254 || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some((local, domain)) = s.split_once('@') else { return false };
    if domain.contains('@') { return false; }

    // local part
    if local.is_empty() || local.len() > 64 || local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return false;
    }
    let local_ok = local
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+/=?^_`{|}~.-".contains(c));
    if !local_ok { return false; }

    // domain
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 { return false; }
    for l in &labels {
        if l.is_empty() || l.len() > 63 || l.starts_with('-') || l.ends_with('-') {
            return false;
        }
        if !l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return false;
        }
    }
    let tld = labels[labels.len() - 1];
    tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())
}

pub fn is_url(s: &str) -> bool {
    if s.chars().any(|c| c.is_whitespace()) { return false; }
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"));
    let Some(rest) = rest else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or("");
    let host = host.split(':').next().unwrap_or("");
    !host.is_empty() && !host.starts_with('.') && !host.ends_with('.')
}

pub fn is_phone(s: &str) -> bool {
    let body = s.strip_prefix('+').unwrap_or(s);
    if !body.chars().all(|c| c.is_ascii_digit() || " -().".contains(c)) {
        return false;
    }
    let digits = body.chars().filter(|c| c.is_ascii_digit()).count();
    (7..=15).contains(&digits)
}

pub fn is_date(s: &str) -> bool {
    let p: Vec<&str> = s.split('-').collect();
    if p.len() != 3 || p[0].len() != 4 || p[1].len() != 2 || p[2].len() != 2 {
        return false;
    }
    let (Ok(y), Ok(m), Ok(d)) = (p[0].parse::<u32>(), p[1].parse::<u32>(), p[2].parse::<u32>()) else {
        return false;
    };
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let max = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if leap { 29 } else { 28 },
        _ => return false,
    };
    d >= 1 && d <= max
}

pub fn is_uuid(s: &str) -> bool {
    let p: Vec<&str> = s.split('-').collect();
    let lens = [8, 4, 4, 4, 12];
    p.len() == 5
        && p.iter()
        .zip(lens)
        .all(|(x, n)| x.len() == n && x.chars().all(|c| c.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email() {
        assert!(is_email("a.b+c@example.com"));
        assert!(!is_email("a@b"));
        assert!(!is_email("a..b@example.com"));
        assert!(!is_email("@example.com"));
        assert!(!is_email("a@-example.com"));
        assert!(!is_email("a b@example.com"));
    }

    #[test]
    fn misc() {
        assert!(is_phone("+964 770 123 4567"));
        assert!(!is_phone("12ab"));
        assert!(is_date("2024-02-29"));
        assert!(!is_date("2023-02-29"));
        assert!(is_url("https://example.com/path?q=1"));
        assert!(!is_url("ftp://example.com"));
        assert!(is_uuid("123e4567-e89b-12d3-a456-426614174000"));
    }

    #[test]
    fn text_flow() {
        let form = FormValidator::new()
            .field(FormField::builder("email").required().email())
            .field(FormField::builder("age").integer().range(13.0, 120.0));

        // chunked value
        form.push_text("email", b"user@exa", false);
        form.push_text("email", b"mple.com", true);
        form.push_text("age", b"200", true);

        let err = form.validate().unwrap_err();
        assert!(err.contains_key("age"));
        assert!(!err.contains_key("email"));

        // last value wins
        form.push_text("age", b"30", true);
        let ok = form.validate().unwrap();
        assert_eq!(ok.get("email"), Some("user@example.com"));
        assert_eq!(ok.parse::<u32>("age"), Some(30));
    }

    #[test]
    fn own_values() {
        let form = FormValidator::new()
            .field(FormField::builder("email").required().email())
            .field(FormField::builder("age").integer());

        assert!(form.validate_value("email", "nope").is_err());
        assert_eq!(form.validate_value("email", "  a@b.co ").unwrap(), "a@b.co");

        let err = form.validate_map([("email", "bad"), ("age", "x")]).unwrap_err();
        assert!(err.contains_key("email") && err.contains_key("age"));

        let ok = form.validate_map([("email", "a@b.co"), ("age", "5")]).unwrap();
        assert_eq!(ok.parse::<u8>("age"), Some(5));
    }

    #[test]
    fn default_messages_en_ar() {
        let form = FormValidator::new()
            .field(FormField::builder("age").label_ar("العمر").integer());
        let err = form.validate_map([("age", "x")]).unwrap_err();
        assert_eq!(err.first(Lang::En), Some("'age' must be an integer"));
        assert_eq!(err.first(Lang::Ar), Some("يجب أن يكون الحقل العمر رقماً صحيحاً"));
    }

    #[test]
    fn custom_message_per_error() {
        let form = FormValidator::new().field(
            FormField::builder("name")
                .required()
                .min_len(3)
                .message_for(ErrorKind::Required, ("Name needed", "الاسم مطلوب")),
        );

        // required -> custom message
        let err = form.validate().unwrap_err();
        assert_eq!(err.first(Lang::Ar), Some("الاسم مطلوب"));
        assert_eq!(err.first(Lang::En), Some("Name needed"));

        // min_len -> still the default message
        form.set_value("name", "ab");
        let err = form.validate().unwrap_err();
        assert_eq!(err.first(Lang::En), Some("'name' must be at least 3 characters"));
    }

    #[test]
    fn field_wide_message() {
        let form = FormValidator::new().field(
            FormField::builder("email").required().email().message(("Bad email", "بريد غير صحيح")),
        );
        let err = form.validate_map([("email", "x")]).unwrap_err();
        assert_eq!(err.get("email", Lang::Ar), vec!["بريد غير صحيح"]);
    }

    #[test]
    fn first_error_option() {
        let form = FormValidator::new()
            .field(FormField::builder("email").required().email());
        assert!(form.first_error(Lang::En).is_some());
        form.set_value("email", "a@b.co");
        assert_eq!(form.first_error(Lang::En), None);
    }

    #[test]
    fn accept_language() {
        assert_eq!(Lang::from_accept_language("ar-IQ,ar;q=0.9,en;q=0.8"), Lang::Ar);
        assert_eq!(Lang::from_accept_language("fr,en;q=0.8"), Lang::En);
        assert_eq!(Lang::from_accept_language(""), Lang::En);
    }
}