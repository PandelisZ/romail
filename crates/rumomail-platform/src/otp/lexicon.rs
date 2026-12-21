//! The word lists and patterns behind the extractor. All patterns are
//! compiled once; the `regex` crate guarantees linear-time matching.

use regex::Regex;

pub(super) struct Lexicon {
    /// Unambiguous one-time-code phrases, many languages.
    pub strong: Regex,
    /// A bare word for "code" in many languages; evidence only when not
    /// disqualified (see [`Lexicon::is_disqualified_generic`]).
    pub generic: Regex,
    /// Expiry and secrecy wording.
    pub urgency: Regex,
    /// Receipts, shipping, bookings, promotions.
    pub commerce: Regex,
    /// Meeting and calendar invitations.
    pub meeting: Regex,
    pub url_or_email: Regex,
    /// Text between a keyword and the candidate that follows it, when the
    /// keyword labels the candidate ("code is: ").
    pub direct_gap: Regex,
    /// Text between a candidate and the keyword that follows it
    /// (" is your GitHub ").
    pub direct_gap_after: Regex,
    /// A unit or currency right after a number.
    pub unit_after: Regex,
    pub currency_before: Regex,
    pub date_before: Regex,
    pub date_after: Regex,
    /// "…, CA " before a ZIP code.
    pub state_before: Regex,
    /// The text before a candidate ends in a label for some other kind of
    /// number.
    other_label: Regex,
    presented: Regex,
    /// A word before "code" that makes it something else.
    modifier_before: Regex,
    /// A word after "code" that makes it something else.
    modifier_after: Regex,
    /// Same words, anywhere inside a strong match.
    modifier_inside: Regex,
}

/// Words that turn "code" into something that is not a one-time code.
const CODE_MODIFIERS: &str = "promo|promotional|promotion|discount|coupon|voucher|gift|offer|referral|\
refer|invite|invitation|zip|postal|post|area|country|dress|source|qr|bar|error|status|tracking|\
product|item|booking|reservation|door|gate|entry|lockbox|wifi|wi-fi|colou?r|tax|hs|swift|sort|\
iban|bic|airport|vendor|cost|project|exit|response|http|cheat|redemption|redeem|licen[sc]e|alarm|garage|safe|lock|locker|building|keypad|pickup|pick-up|collection|retrait|abhol|auth|authori[sz]ation|\
store|branch|ifsc|course|class|team|partner|affiliate|rabatt|gutschein|réduction|reduction|\
descuento|sconto|korting|kortings|aktions|rabattkod|sample|example|legacy|\
machine|binary|clean|html|css|python|rust|java|swift|react";

const MONTHS: &str = "jan|feb|mar|apr|may|jun|jul|aug|sep|sept|oct|nov|dec|january|february|march|\
april|june|july|august|september|october|november|december|januar|februar|märz|mai|juni|juli|\
oktober|dezember|janvier|février|mars|avril|juin|juillet|août|septembre|octobre|novembre|\
décembre|enero|febrero|marzo|abril|mayo|junio|julio|agosto|septiembre|octubre|noviembre|\
diciembre|gennaio|febbraio|aprile|maggio|giugno|luglio|settembre|ottobre|dicembre";

impl Lexicon {
    pub fn new() -> Self {
        let re = |p: &str| Regex::new(p).expect("static pattern");

        // --- strong phrases ------------------------------------------------
        let latin = [
            // English
            r"(?:verification|verifying|security|authentication|authenticator|login|log-in|sign-in|sign in|signin|sign-up|signup|single[- ]use|2fa|mfa|two[- ]factor|two[- ]step|2[- ]step|otp|activation|validation|device|magic|recovery|identity|approval|access|temporary|email|e-mail|sms|reset|unlock|secure|withdrawal|transfer)\s+(?:code|codes|pin|passcode|pass code)",
            r"one[- ]time\s+(?:password|passcode|pass code|pin|code|passphrase|use code|access code|login code|verification code|security code)",
            r"otp",
            r"(?:your|the|temporary|personal)\s+pin\s+(?:is|code is)",
            r"(?:is|as)\s+your\s+(?:[\w.'&-]+\s+){0,4}?(?:code|pin|passcode)",
            r"your\s+(?:[\w.'&-]+\s+){0,3}?code\s+is",
            r"(?:code|pin)\s+to\s+(?:verify|confirm|sign|log|complete|continue|finish|reset|authenticate|access)",
            r"enter\s+(?:this|the|the\s+following|your)\s+(?:\w+\s+)?code",
            r"(?:verify|confirm)\s+(?:your|it'?s you|that it'?s you|your identity)[^.\n]{0,60}?code",
            r"steam guard code",
            // French
            r"code\s+(?:de|d')\s?(?:vérification|verification|sécurité|securite|confirmation|authentification|connexion|validation|activation|accès|acces)",
            r"code\s+à\s+usage\s+unique",
            r"votre\s+code",
            r"mot de passe (?:à usage unique|unique|temporaire)",
            // Spanish
            r"(?:código|codigo|clave)\s+de\s+(?:verificación|verificacion|seguridad|confirmación|confirmacion|acceso|autenticación|autenticacion|inicio de sesión|activación|activacion|validación|validacion|un solo uso)",
            r"(?:tu|su)\s+(?:código|codigo)\s+(?:es|de)",
            r"contraseña (?:de un solo uso|temporal|única)",
            // Portuguese
            r"(?:código|codigo)\s+de\s+(?:verificação|verificacao|segurança|seguranca|confirmação|confirmacao|acesso|autenticação|autenticacao|ativação|ativacao|validação|validacao|uso único)",
            r"(?:seu|teu)\s+(?:código|codigo)\s+(?:é|e|de)",
            // German
            r"(?:bestätigungs|bestaetigungs|sicherheits|verifizierungs|verifikations|einmal|anmelde|zugangs|prüf|pruef|authentifizierungs|freischalt|aktivierungs|login-?|sms-?|zugriffs)code",
            r"einmal-?(?:passwort|kennwort|pin)",
            r"(?:ihr|dein)\s+(?:[\w-]+\s+)?code\s+(?:lautet|ist)",
            r"(?:mtan|smstan|pushtan|chiptan|tan-code|ihre\s+tan|tan\s+lautet)",
            // Italian
            r"codice\s+(?:di|d')\s?(?:verifica|sicurezza|conferma|accesso|autenticazione|attivazione|controllo)",
            r"(?:il\s+tuo|il\s+suo)\s+codice",
            r"codice\s+(?:temporaneo|monouso|usa e getta)",
            r"password\s+(?:temporanea|monouso)",
            // Dutch
            r"(?:verificatie|beveiligings|bevestigings|inlog|toegangs|controle|activatie|authenticatie)code",
            r"eenmalige\s+(?:code|wachtwoord|inlogcode|toegangscode)",
            r"(?:je|uw)\s+code\s+is",
            // Scandinavian
            r"(?:verifierings|säkerhets|engångs|bekräftelse|inloggnings|verifiserings|bekreftelses|engangs|bekræftelses|sikkerheds|sikkerhets|innloggings|bekreftelse|aktiverings)(?:kod|kode|koden|koden)",
            r"(?:din|ditt)\s+(?:kod|kode)\s+(?:är|er)",
            // Polish, Czech, Slovak
            r"kod\s+(?:weryfikacyjny|potwierdzający|potwierdzajacy|bezpieczeństwa|bezpieczenstwa|logowania|dostępu|dostepu|aktywacyjny|jednorazowy|autoryzacyjny|sms)",
            r"jednorazow[yea]\s+(?:kod|hasło|haslo)",
            r"(?:ověřovací|overovaci|potvrzovací|bezpečnostní|overovací|jednorázový)\s+kód",
            // Turkish
            r"(?:doğrulama|dogrulama|güvenlik|guvenlik|onay|giriş|giris|aktivasyon|tek kullanımlık|tek kullanimlik)\s+(?:kodu|kodunuz|kod|şifresi|şifreniz|sifresi)",
            // Finnish, Hungarian, Romanian
            r"(?:vahvistus|varmistus|varmennus|turva|kertakäyttö)koodi\w*",
            r"(?:ellenőrző|megerősítő|biztonsági|egyszer használatos|hitelesítő)\s+kód\w*",
            r"cod(?:ul)?\s+(?:de|tău de|dvs\. de)\s+(?:verificare|securitate|confirmare|acces|autentificare)",
            // Indonesian / Malay, Vietnamese
            r"kode\s+(?:verifikasi|otp|keamanan|konfirmasi|login|akses|otentikasi|rahasia)",
            r"kod\s+(?:pengesahan|keselamatan)",
            r"mã\s+(?:xác minh|xác nhận|xác thực|otp|bảo mật|đăng nhập)",
        ];
        let non_latin = [
            // Russian, Ukrainian, Bulgarian
            r"код\s+(?:подтверждения|проверки|безопасности|доступа|авторизации|активации|верификации|для\s+входа|підтвердження|перевірки|безпеки|за\s+потвърждение)",
            r"(?:проверочный|одноразовый|секретный|ваш|твой)\s+код",
            r"одноразовый\s+пароль",
            r"код\s+(?:[\wа-яё]+\s+){0,2}?(?:—|-|:)\s",
            // Greek
            r"κωδικός\s+(?:επαλήθευσης|επιβεβαίωσης|ασφαλείας|πρόσβασης|μίας\s+χρήσης)",
            // Chinese
            r"验证码|驗證碼|校验码|校驗碼|动态码|動態碼|动态密码|動態密碼|安全码|安全碼|确认码|確認碼|登录码|登入碼|认证码|認證碼|一次性密码|一次性密碼|口令",
            // Japanese
            r"認証コード|確認コード|検証コード|セキュリティコード|セキュリティーコード|ワンタイム|ログインコード|認証番号|確認番号|暗証番号|本人確認コード|パスコード",
            // Korean
            r"인증\s?번호|인증\s?코드|보안\s?코드|확인\s?코드|일회용\s?(?:비밀번호|코드)|로그인\s?코드",
            // Arabic, Persian, Hebrew
            r"رمز\s+(?:التحقق|التأكيد|الأمان|الدخول|التفعيل)|كود\s+(?:التحقق|التفعيل|التأكيد)|كلمة\s+المرور\s+لمرة\s+واحدة|کد\s+(?:تایید|تأیید|فعال‌سازی|ورود)",
            r"קוד\s+(?:ה?אימות|ה?אבטחה|ה?גישה|ה?כניסה|חד[- ]פעמי)|סיסמה\s+חד[- ]פעמית",
            // Hindi, Thai
            r"सत्यापन\s+कोड|ओटीपी|वेरिफिकेशन\s+कोड|सुरक्षा\s+कोड",
            r"รหัสยืนยัน|รหัส\s?otp|รหัสผ่านครั้งเดียว|รหัสความปลอดภัย|รหัสเข้าสู่ระบบ",
        ];
        let strong = format!(
            r"(?i)\b(?:{})\b|(?i:{})",
            latin.join("|"),
            non_latin.join("|")
        );

        // --- a bare "code" ---------------------------------------------------
        let generic = concat!(
            r"(?i)\b(?:codes?|código|codigo|códigos|codice|kod|kode|koden|kodu|kodunuz|koodi|kód|",
            r"passcode|pass code|passkey|code-?nummer)\b",
            r"|(?i:код|кода|コード|코드|رمز|كود|کد|קוד|कोड|รหัส)",
        );

        let urgency = concat!(
            r"(?i)\b(?:expires?|expired?|expiring|valid for|valid only|is valid|only valid|",
            r"don'?t share|do not share|never share|not share (?:it|this)|didn'?t request|",
            r"did not request|if you did not|if you didn'?t|if this wasn'?t you|wasn'?t you|",
            r"never ask (?:you )?for|läuft|gültig|gueltig|valable|expirera?|expira|caduca|",
            r"válido|valido|válida|valida|scade|scadrà|verloopt|geldig|ważny|wazny|geçerli|",
            r"gecerli|giltig|gyldig|voimassa|berlaku|hiệu lực|niemandem|ne partagez|",
            r"no compartas|não compartilhe|non condividere|deel deze|nie udostępniaj)\b",
            r"|(?i:действителен|действует|истекает|никому не сообщайте|не сообщайте|дійсний|",
            r"有效|失效|过期|過期|分钟内|分鐘內|请勿|請勿|有効|期限|共有しない|教えない|유효|만료|",
            r"صالح|تنتهي|לא לשתף|בתוקף|มีอายุ|หมดอายุ|मान्य)",
        );

        let commerce = concat!(
            r"(?i)\b(?:order\s+(?:confirmation|confirmed|number|no\.?|#|summary|details|total|",
            r"status|id|placed|received|update)|your\s+(?:recent\s+)?order|order\s+has|",
            r"thanks?\s+(?:you\s+)?for\s+(?:your\s+)?(?:order|purchase|shopping|booking)|",
            r"receipt|invoice|subtotal|shipping|shipped|shipment|dispatched|out\s+for\s+delivery|",
            r"delivered|tracking|track\s+your|package|parcel|refund|itinerary|reservation|",
            r"booking|check-in|boarding|flight|discount|coupon|promo|sale\s+ends|",
            r"free\s+shipping|shop\s+now|checkout|newsletter|payment\s+(?:received|due)|",
            r"statement\s+is|bill\s+is|rechnung|bestellung|bestellnummer|versand|lieferung|",
            r"commande|livraison|facture|pedido|envío|envio|factura|ordine|spedizione|fattura|",
            r"bestelling|verzending|factuur|zamówienie|zamowienie|sipariş|siparis|",
            r"view\s+in\s+browser|this\s+week|weekly\s+digest|monthly\s+digest)\b",
            r"|\d\s?%\s+(?:off|rabatt|de\s+réduction|de\s+descuento|korting)",
            r"|(?i:订单|訂單|ご注文|注文番号|주문|заказ|доставк)",
        );

        let meeting = concat!(
            r"(?i)\b(?:meeting\s+id|webinar\s+id|conference\s+id|join\s+zoom\s+meeting|",
            r"zoom\s+meeting|google\s+meet|teams\s+meeting|join\s+(?:the\s+)?meeting|",
            r"dial[- ]in|invitation\s+from\s+google\s+calendar|calendar\s+invitation|",
            r"invitation:|updated\s+invitation|accepted:|declined:|rsvp|add\s+to\s+calendar|",
            r"meeting\s+passcode|meeting\s+password|besprechungs-id|réunion\s+zoom)",
        );

        let other_label = concat!(
            r"(?i)(?:\b(?:order|bestellung|bestellnummer|bestell-nr|auftrag|auftragsnummer|",
            r"commande|pedido|ordine|bestelling|zamówienie|zamówienia|sipariş|invoice|rechnung|",
            r"rechnungsnummer|facture|factura|fattura|factuur|receipt|quittung|beleg|tracking|",
            r"sendungsnummer|sendung|shipment|parcel|package|paket|colis|reference|referenz|",
            r"référence|referencia|ref|ticket|case|incident|booking|buchung|buchungsnummer|",
            r"reservation|reservierung|itinerary|pnr|record\s+locator|account|acct|konto|",
            r"kontonummer|customer|kunde|kunden|kundennummer|client|member|membership|",
            r"mitglied|policy|claim|card|karte|ending\s+in|ends\s+in|ending\s+with|ending|",
            r"last\s+4|last\s+four|phone|tel|telephone|telefon|téléphone|teléfono|call|dial|",
            r"fax|mobile|cell|whatsapp|zip|plz|po\s+box|p\.o\.\s+box|postfach|suite|ste|apt|",
            r"unit|room|floor|transaction|txn|payment|zahlung|flight|flug|train|gate|seat|",
            r"promo|coupon|discount|voucher|gutschein|gift|sku|item|artikel|model|version|",
            r"build|release|issue|pull\s+request|pr|commit|meeting\s+id|webinar\s+id|",
            r"conference\s+id|id|total|amount|betrag|balance|price|preis|subtotal|qty|",
            r"quantity|menge|page|seite|line|port|ext|extension|bug|job|lot|vat|tax|ssn|ein|",
            r"isbn|imei|serial|part|rev|revision|tracking\s+code|booking\s+code|",
            r"reservation\s+code|promo\s+code|discount\s+code|coupon\s+code|gift\s+code|",
            r"voucher\s+code|referral\s+code|zip\s+code|postal\s+code|area\s+code|",
            r"error\s+code|status\s+code|product\s+code|item\s+code)",
            r"[ \t]*(?:number|numbers|num|no\.?|nr\.?|nummer|numéro|número|numero|id|#|n°|№)?",
            r"[ \t]*(?:is|are|war|ist|est|es)?[ \t]*[:#.\-–=]?[ \t]*\n?[ \t]*",
            r"|\b(?:no\.|nr\.?|n°|number|nummer|numéro|número|numero)[ \t]*[:#]?[ \t]*\n?[ \t]*",
            r"|[#№][ \t]*",
            r"|(?:注文番号|订单号|訂單號|订单编号|電話|电话|电话号码|주문번호|전화|номер\s+заказа|заказ|тел\.?|телефон)\s*[:：]?\s*)$",
        );

        Lexicon {
            strong: re(&strong),
            generic: re(generic),
            urgency: re(urgency),
            commerce: re(commerce),
            meeting: re(meeting),
            url_or_email: re(
                r"(?i)\b(?:https?://|www\.)[^\s<>]+|[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}",
            ),
            direct_gap: re(concat!(
                r"(?i)^(?:[^\n.:!?]{0,48}[:：]\s*$|\s*(?:for|pour|für|para|per|voor)\s+[^\n.:]{1,32}?)?",
                r"(?:\s|[:：=\-–—>*`_|(\[«»]|[\x22'“”‘’]",
                r"|\b(?:is|was|are|below|here|following|as\s+follows|est|ist|lautet|es|é|è|er|är|",
                r"on|jest|to|adalah|là|olarak)\b",
                r"|は|が|为|為|是|：|هو|הוא)*$",
            )),
            direct_gap_after: re(concat!(
                r"(?i)^\s*(?:(?:is|as|est|ist|es|é|è|er|är|jest|adalah|là)\s+",
                r"(?:your|the|a|votre|ton|ihr|dein|tu|su|seu|sua|il\s+tuo|uw|je|din|ditt|twój|",
                r"kode|mã)?\s*[^.\n:]{0,40}",
                r"|[-–—:]\s*(?:your|the)?\s*[^.\n:]{0,32}",
                r"|[^.\n\x00-\x7f]{0,14}\s?)$",
            )),
            unit_after: re(concat!(
                r"(?i)^(?:\s?(?:%|percent|seconds?|secs?|minutes?|mins?|hours?|hrs?|days?|weeks?|",
                r"months?|years?|points?|pts|px|kb|mb|gb|tb|km|kg|lbs?|miles?|meters?|metres?|",
                r"usd|eur|gbp|inr|cad|aud|chf|jpy|dollars?|euros?|pounds?|rupees?|items?|people|",
                r"users?|members?|customers?|accounts?|teams?|devices?|attacks?|times|steps|calories|kcal|views?|followers?|likes|",
                r"subscribers?|downloads?|employees|orders|reviews|votes|comments|words|pages|",
                r"rows|records|files|requests|sq\.?\s?ft|sqft|mah|rpm|mph|kwh|bytes|tokens|",
                r"credits|coins|stars|commits|issues|minuten|sekunden|stunden|tage|minutos|",
                r"segundos|horas|días|minuti|secondi|ore|giorni|heures|jours|secondes|kr|zł|",
                r"a\.?m\.?|p\.?m\.?)\b",
                r"|\s?(?:分|秒|円|元|원|名|件|個|个|人|年|月|日|時|时|点|點|回|次|万|億|亿|개|명))",
            )),
            currency_before: re(concat!(
                r"(?i)(?:\b(?:usd|eur|gbp|inr|cad|aud|chf|jpy|rs\.?|sek|nok|dkk|pln|brl|mxn|cny|",
                r"rmb|krw|try|rub|zar|sgd|hkd|nzd|aed|sar)|[$€£¥₹₽₩])\s?$",
            )),
            date_before: re(&format!(
                r"(?i)(?:\b(?:{MONTHS})\.?,?\s+(?:\d{{1,2}}(?:st|nd|rd|th)?,?\s+)?|©\s?|\(c\)\s?|\bcopyright\s+(?:©\s?|\(c\)\s?)?|\d{{1,2}}(?:st|nd|rd|th)\s+)$"
            )),
            date_after: re(&format!(r"(?i)^\s?(?:{MONTHS})\b")),
            state_before: re(r",\s?[A-Z]{2}\s$"),
            other_label: re(other_label),
            presented: re(r#"(?i)(?:[:：]|\b(?:is|est|ist|es|é|è|er|är)\b)\s*["'*`]*$"#),
            modifier_before: re(&format!(r"(?i)\b(?:{CODE_MODIFIERS})[\s-]*$")),
            modifier_after: re(concat!(
                r"(?i)^\s+(?:of\s+conduct|of\s+ethics|review|reviews|base|snippets?|changes?|",
                r"samples?|blocks?|freeze|quality|coverage|owners?|editor|generation|repository|",
                r"signing|style|examples?|refactor|diff|merge)\b",
            )),
            modifier_inside: re(&format!(r"(?i)\b(?:{CODE_MODIFIERS})\b")),
        }
    }

    /// A bare "code" preceded by "promo", "zip", "tracking", … or followed by
    /// "of conduct", "review", … is not about one-time codes.
    pub fn is_disqualified_generic(&self, text: &str, start: usize, end: usize) -> bool {
        let before = tail(&text[..start], 24);
        let after = head(&text[end..], 24);
        self.modifier_before.is_match(before) || self.modifier_after.is_match(after)
    }

    /// A strong match such as "is your promo code" must not count either.
    pub fn strong_is_disqualified(&self, text: &str, start: usize, end: usize) -> bool {
        self.modifier_inside.is_match(&text[start..end])
            || self.modifier_before.is_match(tail(&text[..start], 24))
    }

    /// The text before a candidate ends in a label for another kind of number.
    pub fn labelled_otherwise(&self, before: &str) -> bool {
        self.other_label.is_match(tail(before, 64))
    }

    /// The text before a lone candidate presents it: "here it is: ", "is ".
    pub fn presented(&self, before: &str) -> bool {
        self.presented.is_match(tail(before, 16))
    }

    /// Upper-case words that are words, not codes.
    pub fn is_common_caps_word(&self, token: &str) -> bool {
        const WORDS: [&str; 44] = [
            "PLEASE",
            "IMPORTANT",
            "NOTICE",
            "SECURITY",
            "VERIFY",
            "EXPIRES",
            "BELOW",
            "ABOVE",
            "LOGIN",
            "ENTER",
            "HELLO",
            "THANKS",
            "WARNING",
            "URGENT",
            "ALERT",
            "EMAIL",
            "PHONE",
            "VALID",
            "HTTPS",
            "TOKEN",
            "CODES",
            "RESET",
            "CLICK",
            "ACCOUNT",
            "PASSWORD",
            "NEVER",
            "SHARE",
            "ANYONE",
            "SECRET",
            "PRIVATE",
            "ACTION",
            "REQUIRED",
            "CONFIRM",
            "ACCESS",
            "DEVICE",
            "MINUTES",
            "HOURS",
            "TODAY",
            "ADMIN",
            "SUPPORT",
            "UPDATE",
            "FINAL",
            "LATER",
            "ATTENTION",
        ];
        WORDS.contains(&token)
    }
}

/// The last `max` bytes of `s`, on a character boundary.
pub(super) fn tail(s: &str, max: usize) -> &str {
    let mut start = s.len().saturating_sub(max);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// The first `max` bytes of `s`, on a character boundary.
pub(super) fn head(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_compile_and_match_the_basics() {
        let lex = Lexicon::new();
        for phrase in [
            "Your verification code",
            "one-time password",
            "Bestätigungscode",
            "código de verificación",
            "code de vérification",
            "验证码",
            "認証コード",
            "인증번호",
            "код подтверждения",
            "is your Facebook confirmation code",
            "OTP",
        ] {
            assert!(lex.strong.is_match(phrase), "{phrase}");
        }
        for phrase in [
            "laptop",
            "shipping",
            "barcode",
            "decode the message",
            "stop",
        ] {
            assert!(!lex.strong.is_match(phrase), "{phrase}");
            assert!(!lex.generic.is_match(phrase), "{phrase}");
        }
    }

    #[test]
    fn modifiers_disqualify_generic_code() {
        let lex = Lexicon::new();
        let check = |text: &str| {
            let m = lex.generic.find(text).expect("has the word");
            lex.is_disqualified_generic(text, m.start(), m.end())
        };
        assert!(check("use promo code SAVE20"));
        assert!(check("zip code 94105"));
        assert!(check("our code of conduct"));
        assert!(check("QR-code"));
        assert!(!check("your code is 123456"));
        assert!(!check("confirmation code: 123456"));
    }

    #[test]
    fn other_labels() {
        let lex = Lexicon::new();
        for before in [
            "Order #",
            "Order number: ",
            "Invoice no. ",
            "tracking number ",
            "card ending in ",
            "Call ",
            "Ref: ",
            "Request ID: ",
            "Bestellnummer: ",
        ] {
            assert!(lex.labelled_otherwise(before), "{before:?}");
        }
        for before in [
            "Your verification code is ",
            "confirmation code: ",
            "To verify your account, enter ",
            "Code: ",
        ] {
            assert!(!lex.labelled_otherwise(before), "{before:?}");
        }
    }

    #[test]
    fn tail_and_head_respect_char_boundaries() {
        assert_eq!(tail("ééé", 3), "é");
        assert_eq!(head("ééé", 3), "é");
        assert_eq!(tail("abc", 10), "abc");
    }
}
