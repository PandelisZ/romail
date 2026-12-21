//! Table-driven corpus for the one-time-code extractor (requirement G).
//!
//! Positives: realistic verification mails in many formats and languages;
//! each must yield exactly the expected code with a confidence at or above
//! the default action threshold (`OtpConfig::default().min_confidence`).
//!
//! Negatives: ordinary mail full of numbers (receipts, shipping notices,
//! newsletters, calendar invitations, bank alerts, developer notifications,
//! personal mail); each must yield nothing at all.
//!
//! The mails are synthetic but modelled on what such services send. No real
//! codes or accounts.

use rumomail_core::otp::{OneTimeCodeScanner, OtpConfig, OtpInput};
use rumomail_platform::otp::{Extractor, redact};

struct Positive {
    name: &'static str,
    from: (&'static str, &'static str),
    subject: &'static str,
    body: &'static str,
    code: &'static str,
    service: Option<&'static str>,
}

struct Negative {
    name: &'static str,
    from: (&'static str, &'static str),
    subject: &'static str,
    body: &'static str,
}

const fn p(
    name: &'static str,
    from: (&'static str, &'static str),
    subject: &'static str,
    body: &'static str,
    code: &'static str,
) -> Positive {
    Positive {
        name,
        from,
        subject,
        body,
        code,
        service: None,
    }
}

const fn ps(
    name: &'static str,
    from: (&'static str, &'static str),
    subject: &'static str,
    body: &'static str,
    code: &'static str,
    service: &'static str,
) -> Positive {
    Positive {
        name,
        from,
        subject,
        body,
        code,
        service: Some(service),
    }
}

const fn n(
    name: &'static str,
    from: (&'static str, &'static str),
    subject: &'static str,
    body: &'static str,
) -> Negative {
    Negative {
        name,
        from,
        subject,
        body,
    }
}

const POSITIVES: &[Positive] = &[
    // ----- English, plain six digits --------------------------------------
    ps(
        "github device verification",
        ("GitHub", "noreply@github.com"),
        "[GitHub] Please verify your device",
        "Hey octocat!\n\nA sign in attempt requires further verification because we did not recognize your device. To complete the sign in, enter the verification code on the unrecognized device.\n\nDevice: Firefox on macOS\nVerification code: 482913\n\nIf you did not attempt to sign in to your account, your password may be compromised. Visit https://github.com/settings/security to create a new, strong password for your GitHub account.\n\nThanks,\nThe GitHub Team",
        "482913",
        "GitHub",
    ),
    ps(
        "google g-prefixed",
        ("Google", "no-reply@accounts.google.com"),
        "G-739201 is your Google verification code",
        "G-739201 is your Google verification code.\n\nDon't share this code with anyone.\n\n© 2026 Google LLC, 1600 Amphitheatre Parkway, Mountain View, CA 94043, USA",
        "739201",
        "Google",
    ),
    ps(
        "microsoft account security code",
        (
            "Microsoft account team",
            "account-security-noreply@accountprotection.microsoft.com",
        ),
        "Microsoft account security code",
        "Microsoft account\n\nSecurity code\n\nPlease use the following security code for the Microsoft account jo**@example.com.\n\nSecurity code: 5810372\n\nIf you don't recognize the Microsoft account jo**@example.com, you can click https://account.live.com/dp?ft=abc123456 to remove your email address from that account.\n\nThanks,\nThe Microsoft account team",
        "5810372",
        "Microsoft",
    ),
    ps(
        "apple id code on own line",
        ("Apple", "appleid@id.apple.com"),
        "Verify your Apple Account email address",
        "Verify your Apple Account email address\n\nYou have selected this email address as your new Apple Account. To verify this email address belongs to you, enter the code below on the email verification page:\n\n204615\n\nVerification codes expire after three hours.\n\nWhy you received this email.\nApple requires verification whenever an email address is selected as an Apple Account.\n\nApple Account | Support | Privacy Policy\nCopyright © 2026 One Apple Park Way, Cupertino, CA 95014, United States. All rights reserved.",
        "204615",
        "Apple",
    ),
    ps(
        "amazon otp",
        ("Amazon.com", "account-update@amazon.com"),
        "Amazon password assistance",
        "To verify your identity, please use the following code:\n\n918273\n\nAmazon takes your account security very seriously. Amazon will never email you and ask you to disclose or verify your Amazon password, credit card, or banking account number. Don't share this OTP with anyone.\n\nThis code is valid for 10 minutes.",
        "918273",
        "Amazon",
    ),
    ps(
        "paypal security code",
        ("PayPal", "service@paypal.com"),
        "Your PayPal security code",
        "Hello Ada Lovelace,\n\nYour security code is 640912. It expires in 10 minutes. Don't share this code with anyone.\n\nIf you didn't request a code, please let us know right away.\n\nPayPal\nCopyright © 1999-2026 PayPal. All rights reserved.",
        "640912",
        "PayPal",
    ),
    ps(
        "slack grouped with hyphen",
        ("Slack", "no-reply@slack.com"),
        "Slack confirmation code: 384-920",
        "Confirm your email address\n\nYour confirmation code is below — enter it in your open browser window and we'll help you get signed in.\n\n384-920\n\nIf you didn't request this email, there's nothing to worry about — you can safely ignore it.",
        "384920",
        "Slack",
    ),
    ps(
        "stripe verification",
        ("Stripe", "support@stripe.com"),
        "Your Stripe verification code",
        "Hi there,\n\nYour Stripe verification code is: 371-904.\n\nDon't share this code with anyone; our employees will never ask for the code.\n\nThanks,\nStripe",
        "371904",
        "Stripe",
    ),
    ps(
        "linkedin pin",
        ("LinkedIn", "security-noreply@linkedin.com"),
        "Ada, here's your PIN",
        "Hi Ada,\n\nWe noticed a sign-in attempt from a new device. Please use this verification code to complete your sign in.\n\n  615243\n\nThis code will expire in 15 minutes.\n\nThanks for helping us keep your account secure.\nThe LinkedIn Team",
        "615243",
        "LinkedIn",
    ),
    ps(
        "discord six digits",
        ("Discord", "noreply@discord.com"),
        "Your Discord verification code",
        "Hey ada,\n\nYour Discord verification code is: 907152\n\nDon't share this code with anyone.\n\nIf you didn't ask for this code, somebody else may be trying to access your account.",
        "907152",
        "Discord",
    ),
    ps(
        "openai",
        ("OpenAI", "noreply@tm.openai.com"),
        "Your ChatGPT code is 418205",
        "Enter this temporary verification code to continue:\n\n418205\n\nPlease ignore this email if this wasn't you trying to create a ChatGPT account.",
        "418205",
        "OpenAI",
    ),
    ps(
        "facebook confirmation code after",
        ("Facebook", "security@facebookmail.com"),
        "529183 is your Facebook confirmation code",
        "Hi Ada,\n\nYou recently added ada@example.com to your Facebook account. Please confirm this email address by entering this code:\n\n529183\n\nThanks,\nThe Facebook team",
        "529183",
        "Facebook",
    ),
    ps(
        "instagram",
        ("Instagram", "security@mail.instagram.com"),
        "714630 is your Instagram code",
        "Hi,\n\nSomeone tried to sign up for an Instagram account with ada@example.com. If it was you, enter this confirmation code in the app:\n\n714630",
        "714630",
        "Instagram",
    ),
    ps(
        "twitter single use",
        ("X", "verify@x.com"),
        "Your X confirmation code is 846120",
        "Confirm your email address\n\nThere's one quick step you need to complete before creating your X account. Let's make sure this is the right email address for you — please confirm this is the right address to use for your new account.\n\nPlease enter this verification code to get started on X:\n\n846120\n\nVerification codes expire after two hours.\n\nThanks,\nX",
        "846120",
        "X",
    ),
    p(
        "generic saas login code inline",
        ("Acme Cloud", "login@acmecloud.io"),
        "Your login code",
        "Use the code 250981 to finish signing in to Acme Cloud. The code expires in 5 minutes.",
        "250981",
    ),
    p(
        "magic code with link first",
        ("Notion", "notify@mail.notion.so"),
        "Your temporary Notion login code is 718-294",
        "Login\n\nClick here to log in with this magic link: https://www.notion.so/loginwithemail?token=v02%3A8472910000\n\nOr, copy and paste this temporary login code:\n\n718-294\n\nIf you didn't try to login, you can safely ignore this email.",
        "718294",
    ),
    p(
        "eight digit code",
        ("Coinbase", "no-reply@coinbase.com"),
        "Your verification code",
        "Your Coinbase verification code is 40718253. Never share this code with anyone. Coinbase will never call or text you for it.",
        "40718253",
    ),
    p(
        "four digit code",
        ("Uber", "noreply@uber.com"),
        "Your Uber verification code",
        "Your Uber verification code is 4821. Never share this code with anyone.",
        "4821",
    ),
    p(
        "five digit code",
        ("Telegram", "noreply@telegram.org"),
        "Your login code",
        "Dear Ada,\n\nYour login code is 60417.\n\nDo not give this code to anyone, even if they say they are from Telegram!\n\nIf you didn't request this code by trying to log in on another device, simply ignore this message.",
        "60417",
    ),
    p(
        "seven digit code",
        ("Fjord Bank", "noreply@fjordbank.no"),
        "Security code",
        "Use security code 3948201 to confirm your identity. The code is valid for 3 minutes.",
        "3948201",
    ),
    p(
        "code in subject only, body is a stub",
        ("Northwind", "verify@northwind.com"),
        "Your Northwind verification code is 662017",
        "Please view this message in an HTML-capable mail client.",
        "662017",
    ),
    p(
        "subject keyword, body only the number in a sentence",
        ("Contoso", "noreply@contoso.com"),
        "Your one-time passcode",
        "Hi Ada, here it is: 558204. Thanks for using Contoso!",
        "558204",
    ),
    p(
        "otp wording, bank style",
        ("HDFC Bank", "alerts@hdfcbank.net"),
        "OTP for your transaction",
        "Dear Customer, 804517 is the OTP for your transaction of INR 2,499.00 at AMAZON on card ending 4411. Valid for 10 mins. Do not share OTP with anyone. Call 18002586161 if not done by you.",
        "804517",
    ),
    p(
        "otp is, bank style 2",
        ("SBI", "donotreply@sbi.co.in"),
        "One Time Password",
        "Your OTP is 337906 for login to internet banking. It is valid for 5 minutes. Please do not share it with anyone. Ref no. 8827361120.",
        "337906",
    ),
    p(
        "code spaced 3 3",
        ("WhatsApp", "no-reply@whatsapp.com"),
        "Your WhatsApp code",
        "Your WhatsApp code: 482 019\n\nDon't share this code with others.",
        "482019",
    ),
    p(
        "code spaced 4 4",
        ("Revolut", "no-reply@revolut.com"),
        "Confirm it's you",
        "Enter this verification code in the app to confirm it's you:\n\n4820 1937\n\nThe code expires in 10 minutes.",
        "48201937",
    ),
    p(
        "individually spaced digits",
        ("Tailspin", "id@tailspin.dev"),
        "Tailspin sign-in code",
        "Your sign-in code is:\n\n4 9 3 8 1 7\n\nThis code expires in 15 minutes.",
        "493817",
    ),
    p(
        "alphanumeric upper",
        ("Wingtip", "auth@wingtip.app"),
        "Your verification code",
        "Enter this verification code to continue: G7K2QX\n\nThe code expires in ten minutes.",
        "G7K2QX",
    ),
    p(
        "alphanumeric grouped",
        ("Epic Games", "help@acct.epicgames.com"),
        "Your two-factor sign in code",
        "Hi ada,\n\nYour two-factor sign in code:\n\nH4K-9TZ\n\nThe code will expire in 30 minutes.",
        "H4K9TZ",
    ),
    p(
        "steam guard five alnum",
        ("Steam Support", "noreply@steampowered.com"),
        "Your Steam account: Access from new web or mobile device",
        "Dear ada,\n\nIt looks like you are trying to log in from a new device. Here is the Steam Guard code you need to access your account:\n\nR7KQ2\n\nIf you are not attempting to log in, please change your Steam password.",
        "R7KQ2",
    ),
    p(
        "letters only labelled",
        ("Adatum", "noreply@adatum.io"),
        "Adatum verification code",
        "Your verification code is: QWXKZP\n\nIt expires in 10 minutes.",
        "QWXKZP",
    ),
    p(
        "lowercase mixed labelled",
        ("Fabrikam", "auth@fabrikam.dev"),
        "Sign in to Fabrikam",
        "Your sign-in code: x7k2m9q4\n\nThis code is single use and expires in 15 minutes.",
        "x7k2m9q4",
    ),
    p(
        "code in markdown emphasis",
        ("Vercel", "security@vercel.com"),
        "Sign in to Vercel",
        "Verify your email to log in to Vercel\n\nTo complete the login process, please enter the verification code:\n\n**583920**\n\nIf you didn't attempt to log in but received this email, please ignore it.",
        "583920",
    ),
    p(
        "two numbers, order of sentences",
        ("Litware", "no-reply@litware.com"),
        "Confirm your new device",
        "We received a request from a device in Oslo at 14:32 on 12/03/2026.\n\nYour verification code is 207468.\n\nThis code expires in 10 minutes. Request ID: 99417726.",
        "207468",
    ),
    p(
        "footer with address and year",
        ("Proseware", "accounts@proseware.com"),
        "Proseware email verification",
        "Welcome to Proseware!\n\nPlease enter the verification code 771305 to verify your email address.\n\nProseware Inc., 2200 Mission College Blvd, Santa Clara, CA 95054\n© 2026 Proseware. All rights reserved. Questions? Call 1-800-555-0199.",
        "771305",
    ),
    p(
        "code with for-service gap",
        ("Lucerne", "id@lucernepublishing.com"),
        "Sign-in attempt",
        "Your verification code for Lucerne Publishing is 615098. If this wasn't you, reset your password.",
        "615098",
    ),
    p(
        "passcode wording",
        ("Zoom", "no-reply@zoom.us"),
        "Code for signing in to Zoom",
        "Hello,\n\nHere is your one-time passcode for signing in to your Zoom account:\n\n290417\n\nThe passcode will expire in 10 minutes.",
        "290417",
    ),
    p(
        "authentication code colon no space",
        ("Okta", "noreply@okta.com"),
        "One-time verification code",
        "Authentication code:604982\nThis code expires in 5 minutes.",
        "604982",
    ),
    p(
        "pin wording four digits",
        ("Parcel Locker", "noreply@lockers.example"),
        "Your PIN",
        "Your PIN is 7302. It is valid for 15 minutes. Do not share it with anyone.",
        "7302",
    ),
    p(
        "use X as your code",
        ("Signal", "noreply@signal.org"),
        "Signal verification",
        "Use 513 804 as your Signal verification code. Do not share it.",
        "513804",
    ),
    p(
        "code then is your one-time password",
        ("Trey Research", "noreply@treyresearch.net"),
        "Login",
        "902718 is your one-time password for Trey Research. It will expire in 5 minutes.",
        "902718",
    ),
    p(
        "html derived text with table noise",
        ("Dropbox", "no-reply@dropbox.com"),
        "Your Dropbox security code",
        "Dropbox\n\n\n\nHi Ada,\n\nSomeone just tried to sign in to your Dropbox account.\n\nEnter this security code to finish signing in:\n\n\n   390 157   \n\n\nNot you? Change your password.\n\nThanks!\n- The Dropbox Team",
        "390157",
    ),
    p(
        "year-looking code directly labelled",
        ("Alpine Ski House", "noreply@alpineskihouse.com"),
        "Your verification code",
        "Your verification code is 2024. It expires in 10 minutes.",
        "2024",
    ),
    p(
        "code beside a price in a payment confirmation",
        ("Woodgrove Bank", "secure@woodgrovebank.com"),
        "Verification code for your payment",
        "You are paying EUR 129.99 to Bookshop Ltd with the card ending in 4242.\n\nOne-time code: 418 730\n\nNever share this code. Woodgrove staff will never ask for it.",
        "418730",
    ),
    p(
        "reset code",
        ("Humongous Insurance", "noreply@humongousinsurance.com"),
        "Reset your password",
        "We got a request to reset your password. Enter this reset code in the app: 73920154\n\nIf you didn't ask for this, ignore this email.",
        "73920154",
    ),
    p(
        "access code",
        ("School Portal", "portal@school.example"),
        "Portal access code",
        "Hello,\n\nYour one-time access code is 884201.\n\nEnter it on the login page within 20 minutes.",
        "884201",
    ),
    p(
        "quoted code",
        ("Relecloud", "noreply@relecloud.com"),
        "Relecloud verification",
        "Please enter the verification code \"630418\" in the app to continue.",
        "630418",
    ),
    p(
        "code after a long preamble",
        ("Consolidated Messenger", "auth@consolidatedmessenger.com"),
        "Email verification",
        "Hi Ada,\n\nThanks for signing up for Consolidated Messenger. We want to make sure it's really you. Please enter the following verification code when prompted. If you don't want to create an account, you can ignore this message.\n\nVerification code\n\n164592\n\n(This code is valid for 10 minutes)",
        "164592",
    ),
    p(
        "aws style",
        ("Amazon Web Services", "no-reply@signin.aws"),
        "Verify your identity",
        "Verify your identity\n\nHello,\n\nWe've sent this email because a sign-in to your AWS account requires additional verification.\n\nVerification code:\n\n739104\n\n(This code will expire 10 minutes after it was sent.)\n\nAmazon Web Services will never email you and ask you to disclose or verify your password, credit card, or banking account number.",
        "739104",
    ),
    p(
        "2fa abbreviation",
        ("Kraken", "noreply@kraken.com"),
        "Your 2FA code",
        "2FA code: 501 926. This code expires in 60 seconds.",
        "501926",
    ),
    p(
        "snippet only",
        ("Bitbucket", "noreply@bitbucket.org"),
        "Verification code",
        "Your verification code is 318047. Enter it to verify your email.",
        "318047",
    ),
    p(
        "code with nbsp grouping",
        ("VanArsdel", "id@vanarsdel.com"),
        "Your VanArsdel code",
        "Your verification code is 284\u{a0}615. Keep it secret.",
        "284615",
    ),
    p(
        "full-width digits",
        ("Example JP", "noreply@example.co.jp"),
        "認証コードのお知らせ",
        "認証コード：４０９１２７\n有効期限は10分です。",
        "409127",
    ),
    // ----- Other languages -------------------------------------------------
    p(
        "german bestaetigungscode",
        ("Musterbank", "noreply@musterbank.de"),
        "Ihr Bestätigungscode",
        "Guten Tag,\n\nIhr Bestätigungscode lautet: 482 913\n\nDer Code ist 10 Minuten gültig. Geben Sie ihn niemandem weiter.\n\nMusterbank AG, Hauptstraße 12, 10115 Berlin",
        "482913",
    ),
    p(
        "german sicherheitscode inline",
        ("Beispiel GmbH", "service@beispiel.de"),
        "Sicherheitscode für Ihre Anmeldung",
        "Hallo Ada,\n\nbitte geben Sie den Sicherheitscode 730184 ein, um Ihre Anmeldung abzuschließen. Der Code läuft in 15 Minuten ab.",
        "730184",
    ),
    p(
        "german einmalpasswort",
        ("Stadtwerke", "portal@stadtwerke.example"),
        "Ihr Einmalpasswort",
        "Ihr Einmalpasswort: 91827364\nGültig für 5 Minuten.",
        "91827364",
    ),
    p(
        "french code de verification",
        ("Banque Exemple", "ne-pas-repondre@banque-exemple.fr"),
        "Votre code de vérification",
        "Bonjour,\n\nVotre code de vérification est : 205 817\n\nCe code est valable 10 minutes. Ne le communiquez à personne.\n\nBanque Exemple, 12 rue de la Paix, 75002 Paris",
        "205817",
    ),
    p(
        "french code de securite",
        ("Exemple", "securite@exemple.fr"),
        "Code de sécurité",
        "Saisissez le code de sécurité 649302 pour confirmer votre connexion. Il expire dans 5 minutes.",
        "649302",
    ),
    p(
        "spanish codigo de verificacion",
        ("Banco Ejemplo", "avisos@bancoejemplo.es"),
        "Tu código de verificación",
        "Hola Ada:\n\nTu código de verificación es 718203.\n\nEste código caduca en 10 minutos. No lo compartas con nadie.",
        "718203",
    ),
    p(
        "spanish clave de un solo uso",
        ("Ejemplo Pagos", "noreply@ejemplopagos.mx"),
        "Clave de un solo uso",
        "Usa la clave de un solo uso 55019 para autorizar tu operación. Válida por 3 minutos.",
        "55019",
    ),
    p(
        "portuguese codigo de verificacao",
        ("Exemplo Pay", "naoresponda@exemplopay.com.br"),
        "Seu código de verificação",
        "Olá, Ada!\n\nSeu código de verificação é 830 271.\n\nEle expira em 10 minutos. Não compartilhe este código com ninguém.",
        "830271",
    ),
    p(
        "italian codice di verifica",
        ("Esempio SpA", "noreply@esempio.it"),
        "Il tuo codice di verifica",
        "Ciao Ada,\n\nil tuo codice di verifica è: 462 019\n\nIl codice scade tra 10 minuti. Non condividere questo codice con nessuno.",
        "462019",
    ),
    p(
        "dutch verificatiecode",
        ("Voorbeeld Bank", "noreply@voorbeeldbank.nl"),
        "Je verificatiecode",
        "Hoi Ada,\n\nJe verificatiecode is 905 318.\n\nDeze code is 10 minuten geldig. Deel deze code met niemand.",
        "905318",
    ),
    p(
        "swedish verifieringskod",
        ("Exempel AB", "noreply@exempel.se"),
        "Din verifieringskod",
        "Hej Ada,\n\nDin verifieringskod är 740 291. Koden är giltig i 10 minuter.",
        "740291",
    ),
    p(
        "norwegian engangskode",
        ("Eksempel AS", "noreply@eksempel.no"),
        "Engangskode",
        "Din engangskode er 318 604. Koden er gyldig i 5 minutter. Ikke del den med noen.",
        "318604",
    ),
    p(
        "polish kod weryfikacyjny",
        ("Przykład", "noreply@przyklad.pl"),
        "Kod weryfikacyjny",
        "Twój kod weryfikacyjny to: 592 047\n\nKod jest ważny przez 10 minut. Nie udostępniaj go nikomu.",
        "592047",
    ),
    p(
        "turkish dogrulama kodu",
        ("Örnek", "noreply@ornek.com.tr"),
        "Doğrulama kodunuz",
        "Merhaba Ada,\n\nDoğrulama kodunuz: 407 618\n\nBu kod 3 dakika boyunca geçerlidir.",
        "407618",
    ),
    p(
        "russian kod podtverzhdeniya",
        ("Пример", "noreply@primer.ru"),
        "Код подтверждения",
        "Здравствуйте!\n\nВаш код подтверждения: 381 947\n\nКод действителен 10 минут. Никому не сообщайте его.",
        "381947",
    ),
    p(
        "russian inline",
        ("Пример Банк", "noreply@primerbank.ru"),
        "Вход в личный кабинет",
        "Одноразовый пароль для входа — 604815. Никому не сообщайте его.",
        "604815",
    ),
    p(
        "chinese simplified",
        ("示例科技", "noreply@shili.cn"),
        "您的验证码",
        "您好！\n\n您的验证码是 829104，5分钟内有效。请勿向任何人泄露。",
        "829104",
    ),
    p(
        "chinese no spaces",
        ("示例", "service@shili.com.cn"),
        "登录验证",
        "【示例】验证码473920，用于登录，10分钟内有效。",
        "473920",
    ),
    p(
        "chinese traditional",
        ("範例銀行", "noreply@fanli.com.tw"),
        "驗證碼通知",
        "您的驗證碼為：618 204，請於 5 分鐘內輸入。請勿將驗證碼告知他人。",
        "618204",
    ),
    p(
        "japanese ninshou code",
        ("サンプル", "noreply@sample.co.jp"),
        "【サンプル】認証コードのお知らせ",
        "サンプルをご利用いただきありがとうございます。\n\n認証コードは 493817 です。\n\nこのコードの有効期限は10分です。他の人には教えないでください。",
        "493817",
    ),
    p(
        "japanese glued",
        ("サンプル", "auth@sample.jp"),
        "確認コード",
        "確認コードは730295です。10分以内に入力してください。",
        "730295",
    ),
    p(
        "korean injeung beonho",
        ("예시", "noreply@yesi.co.kr"),
        "인증번호 안내",
        "안녕하세요.\n\n인증번호는 [482915] 입니다.\n\n인증번호는 3분간 유효합니다.",
        "482915",
    ),
    p(
        "arabic",
        ("مثال", "noreply@mithal.sa"),
        "رمز التحقق",
        "رمز التحقق الخاص بك هو: 593018\nلا تشارك هذا الرمز مع أي شخص. الرمز صالح لمدة 10 دقائق.",
        "593018",
    ),
    p(
        "hebrew",
        ("דוגמה", "noreply@dugma.co.il"),
        "קוד אימות",
        "קוד האימות שלך הוא: 274916\nהקוד בתוקף ל-10 דקות. אין לשתף אותו עם אף אחד.",
        "274916",
    ),
    p(
        "hindi",
        ("उदाहरण", "noreply@udaharan.in"),
        "आपका सत्यापन कोड",
        "आपका सत्यापन कोड 640281 है। यह 10 मिनट के लिए मान्य है।",
        "640281",
    ),
    p(
        "indonesian",
        ("Contoh", "noreply@contoh.co.id"),
        "Kode verifikasi Anda",
        "Kode verifikasi Anda adalah 815 302. Jangan berikan kode ini kepada siapa pun. Berlaku selama 5 menit.",
        "815302",
    ),
    p(
        "vietnamese",
        ("Ví Dụ", "noreply@vidu.vn"),
        "Mã xác minh của bạn",
        "Mã xác minh của bạn là 947205. Mã có hiệu lực trong 5 phút.",
        "947205",
    ),
    p(
        "thai",
        ("ตัวอย่าง", "noreply@tuayang.co.th"),
        "รหัสยืนยันของคุณ",
        "รหัสยืนยันของคุณคือ 306817 รหัสมีอายุ 5 นาที",
        "306817",
    ),
    p(
        "finnish",
        ("Esimerkki", "noreply@esimerkki.fi"),
        "Vahvistuskoodisi",
        "Hei Ada,\n\nVahvistuskoodi: 518 302\n\nKoodi on voimassa 10 minuuttia.",
        "518302",
    ),
    p(
        "czech",
        ("Příklad", "noreply@priklad.cz"),
        "Ověřovací kód",
        "Váš ověřovací kód je 640 917. Platnost kódu je 10 minut.",
        "640917",
    ),
    p(
        "greek",
        ("Παράδειγμα", "noreply@paradeigma.gr"),
        "Κωδικός επαλήθευσης",
        "Ο κωδικός επαλήθευσης σας είναι: 729 406",
        "729406",
    ),
    p(
        "danish",
        ("Eksempel", "noreply@eksempel.dk"),
        "Din bekræftelseskode",
        "Hej Ada\n\nDin bekræftelseskode er 284 019. Koden udløber om 10 minutter.",
        "284019",
    ),
    p(
        "hungarian",
        ("Példa", "noreply@pelda.hu"),
        "Ellenőrző kód",
        "Az Ön ellenőrző kódja: 913 624\nA kód 10 percig érvényes.",
        "913624",
    ),
    p(
        "romanian",
        ("Exemplu", "noreply@exemplu.ro"),
        "Codul de verificare",
        "Codul tău de verificare este 470 285. Codul expiră în 10 minute.",
        "470285",
    ),
    p(
        "ukrainian",
        ("Приклад", "noreply@pryklad.ua"),
        "Код підтвердження",
        "Ваш код підтвердження: 836 501. Нікому не повідомляйте цей код.",
        "836501",
    ),
    // ----- Harder shapes ----------------------------------------------------
    p(
        "code among dates and amounts",
        (
            "Graphic Design Institute",
            "accounts@graphicdesigninstitute.com",
        ),
        "Confirm your payout change",
        "On 2026-03-12 at 09:41 someone asked to change the payout account for 3 invoices totalling $4,820.00.\n\nTo approve, enter this security code: 660 418\n\nThe code expires in 30 minutes.",
        "660418",
    ),
    p(
        "two codes, first labelled",
        ("Blue Yonder Airlines", "noreply@blueyonderairlines.com"),
        "Your sign-in verification code",
        "Hello Ada,\n\nVerification code: 502917\n\nFrequent flyer number: 8830417726\n\nThis code expires in 10 minutes.",
        "502917",
    ),
    p(
        "lowercase 'code' only with direct label and urgency",
        ("Margie's Travel", "hello@margiestravel.com"),
        "Finish signing in",
        "Hi Ada,\n\nEnter this code to finish signing in:\n\n381 602\n\nThis code expires in 10 minutes. If you didn't request it, ignore this message.",
        "381602",
    ),
    p(
        "code followed by parenthetical",
        ("City Power & Light", "noreply@citypowerlight.com"),
        "Verify your email",
        "Your email verification code is 927415 (valid for 30 minutes).",
        "927415",
    ),
    p(
        "angle quoted forward of code",
        ("Ada Lovelace", "ada@example.org"),
        "Fwd: Your verification code",
        "can you read me this?\n\n> Your verification code is 715 384\n> It expires in 10 minutes.",
        "715384",
    ),
    p(
        "nine digits grouped, labelled",
        ("First Up Consultants", "auth@firstupconsultants.com"),
        "Your security code",
        "Security code: 204-817-395\nEnter it within 10 minutes.",
        "204817395",
    ),
    p(
        "html text with button labels around",
        ("Figma", "no-reply@figma.com"),
        "Verify your email for Figma",
        "Figma\n\nVerify your email\n\nEnter this verification code in the window where you started signing up for Figma:\n\n8 3 0 2 6 1\n\nThis code expires in 2 hours.\n\nFigma, Inc. 760 Market Street, Floor 10, San Francisco, CA 94102",
        "830261",
    ),
    p(
        "mfa wording",
        ("Southridge Video", "noreply@southridgevideo.com"),
        "MFA code",
        "Your MFA code is 418-207. It is valid for 5 minutes.",
        "418207",
    ),
    p(
        "is your code, service in the middle",
        ("Lamna Healthcare", "noreply@lamnahealthcare.com"),
        "Sign in",
        "739 158 is your Lamna Healthcare patient portal sign-in code.",
        "739158",
    ),
    p(
        "authenticator backup wording",
        ("Wide World Importers", "security@wideworldimporters.com"),
        "Two-step verification",
        "To continue, enter the two-step verification code we generated for you.\n\nCode: 640 283\n\nDidn't request this? Secure your account now.",
        "640283",
    ),
];

const NEGATIVES: &[Negative] = &[
    // ----- Receipts and orders ---------------------------------------------
    n(
        "amazon order confirmation",
        ("Amazon.com", "auto-confirm@amazon.com"),
        "Your Amazon.com order #112-4839201-7738291",
        "Hello Ada,\n\nThank you for shopping with us. We'll send a confirmation when your item ships.\n\nOrder #112-4839201-7738291\nArriving: Thursday, March 14\n\nOrder Total: $1,249.99\n\nShip to: Ada Lovelace, 742 Evergreen Terrace, Springfield, OR 97477",
    ),
    n(
        "apple receipt",
        ("Apple", "no_reply@email.apple.com"),
        "Your receipt from Apple.",
        "Receipt\n\nAPPLE ACCOUNT ada@example.com\nDATE Mar 12, 2026\nORDER ID MK4T92LQ8Z\nDOCUMENT NO. 204918375621\n\niCloud+ with 200GB of Storage\nMonthly\n$2.99\n\nTOTAL $2.99\n\nVisa .... 4242",
    ),
    n(
        "stripe receipt",
        ("Acme Inc", "receipts@stripe.com"),
        "Your receipt from Acme Inc #2048-7731",
        "Receipt from Acme Inc\n\nAmount paid $49.00\nDate paid March 12, 2026\nPayment method Visa - 4242\n\nSummary\nPro plan × 1  $49.00\n\nIf you have any questions, contact us at billing@acme.example or call +1 415-555-0134.\n\nReceipt number 2048-7731\nInvoice number A1B2C3D4-0007",
    ),
    n(
        "restaurant receipt",
        ("Square", "receipts@messaging.squareup.com"),
        "Receipt from Blue Bottle",
        "Blue Bottle\n\n$11.50\n\nLatte 5.50\nCroissant 4.75\nTax 1.25\n\nVisa 1881 (Contactless)\nMar 12 2026 at 8:14 AM\n#Ab3D\nAuth code: 048213\n\n300 Webster St, Oakland, CA 94607",
    ),
    n(
        "paypal payment receipt",
        ("service@paypal.com", "service@paypal.com"),
        "Receipt for your payment to Bookshop Ltd",
        "You sent a payment of $32.80 USD to Bookshop Ltd.\n\nTransaction ID: 8XJ29417KP502734N\nTransaction date: 12 Mar 2026 10:21:07 PDT\n\nInvoice ID: 558204\n\nIt may take a few moments for this transaction to appear in your account.",
    ),
    n(
        "uber trip receipt",
        ("Uber Receipts", "noreply@uber.com"),
        "Your Thursday evening trip with Uber",
        "Total $23.47\nMarch 12, 2026\n\nThanks for riding, Ada\n\nTrip fare $18.20\nBooking fee $2.75\nTolls $2.52\n\nYou rode with Sam\n4.92 rating\nLicense plate 7XKP482\n\n5.31 miles | 18 min",
    ),
    n(
        "invoice due",
        ("Contoso Billing", "billing@contoso.com"),
        "Invoice INV-204817 is due on April 1",
        "Hi Ada,\n\nInvoice INV-204817 for $1,500.00 is due on April 1, 2026.\n\nCustomer number: 884201\nPO number: 4500012893\n\nPay online or by bank transfer. Reference code: 204817",
    ),
    n(
        "subscription renewal",
        ("Netflix", "info@account.netflix.com"),
        "Your membership has renewed",
        "Hi Ada,\n\nYour Netflix membership renewed on March 12, 2026. We charged $15.49 to your Visa ending in 4242.\n\nYour next billing date is April 12, 2026.\n\nQuestions? Call 1-866-579-7172.",
    ),
    n(
        "gift card with redemption code",
        ("Northwind Gifts", "gifts@northwind.com"),
        "You've received a $50 gift card!",
        "Grace sent you a Northwind gift card.\n\nAmount: $50.00\nGift code: NW4K-82LQ-9PZ3\nPIN: 4821\n\nRedeem it at checkout. Expires 12/31/2027.",
    ),
    n(
        "promo code newsletter",
        ("Tailspin Toys", "news@tailspintoys.com"),
        "Spring sale: 20% off everything",
        "Spring is here!\n\nUse code SPRING20 at checkout for 20% off your order. Offer valid until March 31, 2026.\n\nShop now and get free shipping on orders over $50.\n\nUnsubscribe | 4500 Main Street, Dallas, TX 75201",
    ),
    n(
        "discount code plain digits",
        ("Fabrikam Outlet", "deals@fabrikam.com"),
        "Your exclusive code inside",
        "Here's a little something for you.\n\nYour discount code: 482913\n\nEnter it at checkout to save 15% on your next purchase. Valid for 7 days.",
    ),
    n(
        "referral code",
        ("Lyft", "no-reply@lyftmail.com"),
        "Give $10, get $10",
        "Share your referral code ADA48291 with friends. They get $10 off their first ride and you get $10 in ride credit.",
    ),
    // ----- Shipping ---------------------------------------------------------
    n(
        "ups shipment",
        ("UPS", "mcinfo@ups.com"),
        "UPS Update: Package Scheduled for Delivery Today",
        "Hi Ada, your package is arriving today.\n\nTracking Number: 1Z999AA10123456784\nScheduled Delivery: Thursday, 03/12/2026 by 7:00 PM\nShip To: SPRINGFIELD, OR 97477\nUPS Service: UPS Ground\nPackage Weight: 4.2 LBS\nReference Number: 7738291",
    ),
    n(
        "dhl tracking",
        ("DHL", "noreply@dhl.de"),
        "Ihre Sendung ist unterwegs",
        "Guten Tag,\n\nIhre Sendung mit der Sendungsnummer 00340434161094042557 wird voraussichtlich am 14.03.2026 zugestellt.\n\nBestellnummer: 482913\nAbsender: Beispiel GmbH, 10115 Berlin",
    ),
    n(
        "usps tracking code wording",
        ("USPS", "auto-reply@usps.com"),
        "USPS® Expected Delivery on Thursday, March 12, 2026",
        "Your item is out for delivery.\n\nTracking code: 9400111899223197428490\nExpected delivery by 9:00pm\n\nDelivery Instructions: leave at door code 4821",
    ),
    n(
        "pickup locker code",
        ("Amazon Locker", "locker@amazon.com"),
        "Your package is ready for pickup",
        "Your package is ready for pickup at Amazon Locker - Hazel.\n\nPickup code: 583920\n\nPick up your package by March 15, 2026. Order #112-0048291-5538271.",
    ),
    n(
        "fedex delivered",
        ("FedEx", "TrackingUpdates@fedex.com"),
        "Your package has been delivered",
        "Tracking ID 784920175538\nDelivered Thu 3/12/2026 2:47 pm\nSigned for by: A.LOVELACE\nDoor tag number DT104829175538\nWeight 2.00 lb.",
    ),
    n(
        "food delivery with door code",
        ("DoorDash", "no-reply@doordash.com"),
        "Order confirmed: Thai Basil",
        "Your order from Thai Basil is confirmed.\n\nOrder number 48291037\nEstimated arrival 7:15 PM - 7:30 PM\nSubtotal $28.40\nTotal $36.12\n\nDropoff instructions: gate code 2580",
    ),
    // ----- Travel and bookings ---------------------------------------------
    n(
        "airline booking confirmation code",
        (
            "Blue Yonder Airlines",
            "reservations@blueyonderairlines.com",
        ),
        "Your flight confirmation - HX4P9Q",
        "Thanks for booking with Blue Yonder!\n\nConfirmation code: HX4P9Q\n\nFlight BY 1482  SFO → JFK\nDeparts Mar 20, 2026 8:05 AM\nSeat 14C\nTicket number 0162483920175\n\nCheck-in opens 24 hours before departure.",
    ),
    n(
        "hotel reservation",
        ("Alpine Ski House", "stay@alpineskihouse.com"),
        "Reservation confirmed #73920154",
        "Dear Ada,\n\nYour reservation is confirmed.\n\nConfirmation number: 73920154\nCheck-in: Friday, March 20, 2026 (3:00 PM)\nCheck-out: Sunday, March 22, 2026\nRoom rate: $189.00 per night\n\nThe door code for the ski room is 4471.",
    ),
    n(
        "airbnb reservation code",
        ("Airbnb", "automated@airbnb.com"),
        "Reservation confirmed for Lisbon",
        "You're going to Lisbon!\n\nConfirmation code HMXK2P9QZA\nCheck-in Fri, Mar 20 4:00 PM\nGuests 2\nTotal (EUR) €412.50\n\nYour host will send the lockbox code 8842 on the day of arrival.",
    ),
    n(
        "train ticket",
        ("Rail Europe", "tickets@rail.example"),
        "Your e-ticket: Paris → Lyon",
        "Booking reference: QK7T2M\nTrain 6607, coach 12, seat 045\nDeparture 20/03/2026 07:58\nPrice 59,00 EUR\nTicket code 482913750",
    ),
    n(
        "car rental",
        ("Wingtip Rentals", "noreply@wingtiprentals.com"),
        "Your rental agreement 204817395",
        "Rental agreement 204817395\nPick-up: SFO, Mar 20, 2026 10:00\nVehicle: compact, plate 8ABC123\nEstimated total: $214.36\nRoadside assistance: 1-800-555-0142",
    ),
    // ----- Calendar and meetings -------------------------------------------
    n(
        "zoom invitation",
        ("Grace Hopper", "grace@example.com"),
        "Zoom meeting invitation - Weekly sync",
        "Grace Hopper is inviting you to a scheduled Zoom meeting.\n\nTopic: Weekly sync\nTime: Mar 12, 2026 10:00 AM Pacific Time\n\nJoin Zoom Meeting\nhttps://zoom.us/j/84922319987?pwd=abc\n\nMeeting ID: 849 2231 9987\nPasscode: 482913\n\nOne tap mobile\n+16699006833,,84922319987#,,,,*482913# US (San Jose)",
    ),
    n(
        "google calendar invite",
        ("Google Calendar", "calendar-notification@google.com"),
        "Invitation: Design review @ Thu Mar 12, 2026 2pm - 3pm (PDT) (ada@example.com)",
        "Design review\nThursday Mar 12, 2026 ⋅ 2pm – 3pm (Pacific Time - Los Angeles)\n\nJoin with Google Meet\nmeet.google.com/abc-defg-hij\n\nJoin by phone\n(US) +1 415-555-0178 PIN: 482 913 057#\n\nInvitation from Google Calendar\nYou are receiving this email because you are an attendee on the event.",
    ),
    n(
        "teams meeting",
        ("Linus Torvalds", "linus@example.com"),
        "Quarterly planning",
        "Microsoft Teams meeting\n\nJoin on your computer, mobile app or room device\nClick here to join the meeting\n\nMeeting ID: 284 019 573 12\nPasscode: Xk7Q2m\n\nOr call in (audio only)\n+1 323-555-0191,,640283917# United States, Los Angeles\nPhone Conference ID: 640 283 917#",
    ),
    n(
        "webinar reminder",
        ("Relecloud Events", "events@relecloud.com"),
        "Reminder: your webinar starts in 1 hour",
        "Hi Ada,\n\nThis is a reminder that \"Scaling Postgres\" begins in 1 hour.\n\nWebinar ID: 918 2734 6501\nPasscode: 204817\n\nAdd to calendar | Join from PC, Mac, iOS or Android",
    ),
    n(
        "dentist appointment",
        ("Smile Dental", "appointments@smiledental.example"),
        "Appointment reminder",
        "Hi Ada, this is a reminder of your appointment on Monday, March 16, 2026 at 3:30 PM with Dr. Chen.\n\nTo confirm reply YES. To reschedule call 415-555-0126.\n\n2100 Webster Street, Suite 400, San Francisco, CA 94115",
    ),
    // ----- Banking, alerts --------------------------------------------------
    n(
        "card charge alert",
        ("Woodgrove Bank", "alerts@woodgrovebank.com"),
        "Transaction alert",
        "A charge of $45.00 was made on your card ending in 4242 at COFFEE ROASTERS on 03/12/2026.\n\nAvailable balance: $2,481.17\n\nIf you don't recognize this transaction call 1-800-555-0100.",
    ),
    n(
        "statement ready",
        ("Woodgrove Bank", "statements@woodgrovebank.com"),
        "Your March statement is ready",
        "Your statement for the account ending in 8830 is now available.\n\nStatement balance: $1,204.56\nMinimum payment due: $35.00\nPayment due date: 04/05/2026\n\nNever share your password or security code with anyone. We will never ask for it by email.",
    ),
    n(
        "wire transfer",
        ("Fjord Bank", "noreply@fjordbank.no"),
        "Transfer completed",
        "Your transfer of NOK 12 500,00 to account 1503.44.82917 was completed on 12.03.2026.\n\nReference: 73920154\nKID: 004829175538",
    ),
    n(
        "password changed notice",
        ("GitHub", "noreply@github.com"),
        "[GitHub] Your password was changed",
        "Hey octocat!\n\nWe wanted to let you know that your GitHub password was changed.\n\nIf you did not perform this action, you can recover access by entering ada@example.com into the form at https://github.com/password_reset\n\nPlease do not reply to this email with your password. We will never ask for your password, and we strongly discourage you from sharing it with anyone.",
    ),
    n(
        "password reset link only",
        ("Litware", "no-reply@litware.com"),
        "Reset your password",
        "Hi Ada,\n\nWe received a request to reset your password. Click the link below to choose a new one:\n\nhttps://litware.com/reset?token=8f3a1c9e2b7d4f60a15384&uid=482913\n\nThis link expires in 60 minutes. If you didn't request a reset, you can ignore this email. Ticket 2048173.",
    ),
    n(
        "new sign-in alert without code",
        ("Google", "no-reply@accounts.google.com"),
        "Security alert",
        "A new sign-in on Mac\n\nada@example.com\nWe noticed a new sign-in to your Google Account on a Mac device. If this was you, you don't need to do anything. If not, we'll help you secure your account.\n\nCheck activity\n\n© 2026 Google LLC, 1600 Amphitheatre Parkway, Mountain View, CA 94043, USA",
    ),
    n(
        "two-factor enabled notice",
        ("Discord", "noreply@discord.com"),
        "Two-factor authentication enabled",
        "Hey ada,\n\nTwo-factor authentication was enabled on your account on March 12, 2026. From now on you'll need your authenticator app to log in.\n\nKeep your 10 backup codes somewhere safe. Need help? Visit support.",
    ),
    n(
        "2fa marketing mail with numbers",
        ("Contoso Security", "news@contoso.com"),
        "Why 2FA matters in 2026",
        "Last year 120000 accounts were compromised through reused passwords. Turning on 2FA takes 30 seconds and blocks 99.9% of automated attacks.\n\nJoin 48000 teams that already protect their accounts.\n\nRead the 2025 report | Unsubscribe",
    ),
    n(
        "tax document",
        ("Payroll", "payroll@adatum.com"),
        "Your 2025 W-2 is available",
        "Your 2025 Form W-2 is now available in the employee portal.\n\nEmployer EIN: 12-3456789\nEmployee ID: 004821\n\nTotal wages: $98,450.00",
    ),
    // ----- Newsletters and digests -----------------------------------------
    n(
        "tech newsletter",
        ("The Changelog", "news@changelog.example"),
        "Issue #582: Rust 1.100, SQLite 3.54 and more",
        "This week:\n\n- Rust 1.100 released with 4821 merged PRs\n- SQLite 3.54 improves WAL performance by 18%\n- A deep dive into Unicode 17.0\n\n12480 subscribers and counting. View in browser.\n\n© 2026 Changelog Media, 1234 Farnam St, Omaha, NE 68102",
    ),
    n(
        "product update newsletter with code samples",
        ("Vercel", "news@vercel.com"),
        "What's new: faster builds",
        "Build times are down 40% on average. Here is the code you need to opt in:\n\n  export const maxDuration = 300;\n\nWe also shipped 2048 MB functions and support for Node 24. Read the changelog for build 20260312.",
    ),
    n(
        "news digest",
        ("Morning Brief", "brief@news.example"),
        "Thursday briefing: markets, weather, more",
        "Good morning. Here's what you need to know.\n\nThe index closed at 48291.05, up 1.2%. Oil fell to $71.30 a barrel.\n\nIn 1969, Apollo 11 landed on the moon. Today's high: 64°F.\n\nYou are receiving this weekly digest because you subscribed in 2024.",
    ),
    n(
        "charity newsletter",
        ("Helping Hands", "hello@helpinghands.example"),
        "Your impact in 2025",
        "Dear Ada,\n\nThanks to you we served 482913 meals in 2025 across 12 cities. Our goal for 2026 is 600000.\n\nDonate today — text GIVE to 50155 or call 800-555-0164.",
    ),
    n(
        "conference marketing with discount code",
        ("RustConf", "hello@rustconf.example"),
        "RustConf 2026: early bird ends Friday",
        "Join 1200 Rustaceans in Portland, September 8-11, 2026.\n\nEarly bird tickets are $399 until Friday. Use code EARLY2026 for an extra 10% off.\n\nOur code of conduct applies to all attendees.",
    ),
    n(
        "survey invite",
        ("Research Team", "research@proseware.com"),
        "Got 5 minutes? Tell us what you think",
        "We'd love your feedback. The survey takes about 5 minutes and 3000 respondents will receive a $10 gift card.\n\nYour respondent ID: 7738291",
    ),
    // ----- Developer notifications -----------------------------------------
    n(
        "github pull request",
        ("octocat", "notifications@github.com"),
        "[acme/widgets] Fix race in sync engine (#48291)",
        "@octocat requested your review on #48291.\n\nThis fixes the race from issue #47102 by taking the lock before reading the history id.\n\n- 142 additions, 37 deletions\n- commit 9f3a1c2\n\nView it on GitHub or reply to this email directly.",
    ),
    n(
        "ci failure",
        ("CircleCI", "builds@circleci.com"),
        "Failed: acme/widgets main #20418",
        "Build #20418 failed in 3m 12s.\n\nJob test-linux exited with code 101.\nerror[E0308]: mismatched types at src/sync.rs:482\n\nView build details.",
    ),
    n(
        "error tracker",
        ("Sentry", "noreply@md.getsentry.com"),
        "[acme] ConnectionError: status code 503",
        "New alert from acme-backend\n\nConnectionError: upstream returned status code 503\nEvents: 48291 in the last hour\nUsers affected: 1204\nIssue ID: ACME-BACKEND-7KQ",
    ),
    n(
        "code review comment",
        ("Grace Hopper", "notifications@gitlab.example"),
        "Re: widgets | Speed up parser (!7302)",
        "Grace Hopper commented:\n\nThe code in parse_header still allocates on every call; could we reuse the buffer? On my machine it takes 418203 ns per iteration, down from 730184.",
    ),
    n(
        "cloud bill alert",
        ("AWS Billing", "no-reply-aws@amazon.com"),
        "AWS Budgets: budget exceeded",
        "Your budget \"monthly\" has exceeded its limit.\n\nAccount ID: 482913750164\nBudgeted amount: $500.00\nActual amount: $612.48\n\nSign in to the console to review.",
    ),
    n(
        "domain renewal",
        ("Registrar", "billing@registrar.example"),
        "example.org renews on April 2, 2026",
        "Your domain example.org will renew automatically on April 2, 2026 for $14.98.\n\nCustomer number 20481739. Auth code for transfers is available in your dashboard.",
    ),
    // ----- Personal mail ----------------------------------------------------
    n(
        "friend sharing wifi password",
        ("Sam", "sam@example.net"),
        "wifi at the cabin",
        "Hey! The wifi network is CabinNet and the password is pinecone2024. The door code is 4821 and the alarm code is 7730 — disarm within 30 seconds.\n\nSee you Friday!",
    ),
    n(
        "friend with phone number",
        ("Mum", "mum@example.net"),
        "New phone number",
        "Hi love,\n\nMy new number is 07700 900461. The landline is still 020 7946 0958.\n\nDinner on the 14th at 1900?",
    ),
    n(
        "address and zip",
        ("Grace Hopper", "grace@example.com"),
        "Party on Saturday",
        "We're at 1842 Alder Street, Apt 4, Portland, OR 97214. Buzz 2048 at the gate. Bring nothing! It starts at 1830.",
    ),
    n(
        "expense report",
        ("Linus", "linus@example.com"),
        "Q1 numbers",
        "Revenue came in at 482913 against a plan of 450000. Headcount is 128. Customer 20418 churned but 3 enterprise deals closed (deal ids 55019, 55027, 55031).",
    ),
    n(
        "lottery spam",
        ("Lottery Office", "winner@lotto.example"),
        "You have won 1,000,000 EUR!!!",
        "Dear winner, your email was selected in draw 482913. Your winning numbers: 04 12 23 31 44 09. Ticket no. 7738291. Contact agent on +44 7700 900123 with your reference code LT/482/913.",
    ),
    n(
        "phishing-ish invoice",
        ("Billing Dept", "billing@invoices.example"),
        "Invoice 204817 overdue",
        "Your invoice 204817 for 1,299.00 USD is overdue. Call 1 (888) 555-0147 immediately to avoid a late fee. Case 8830417.",
    ),
    n(
        "school newsletter",
        ("Lincoln Elementary", "office@lincoln.example"),
        "Week 28 newsletter",
        "Dear families,\n\nPicture day is March 18. The class code for the reading app is BLUE42 and the school lunch account number is 204817.\n\nPTA meeting in room 1204 at 6:30 PM.",
    ),
    n(
        "library hold",
        ("City Library", "notices@library.example"),
        "Your hold is ready",
        "The item you requested is ready for pickup until 03/19/2026.\n\nTitle: The Art of Computer Programming\nCall number: 005.1 KNU\nBarcode: 31234004829175\nLibrary card: 21234000748291",
    ),
    n(
        "fitness summary",
        ("Strava", "no-reply@strava.com"),
        "Your weekly summary",
        "This week you ran 42.19 km in 3 h 48 min, climbed 1204 m and burned 2847 calories. That's 58312 steps on Sunday alone!",
    ),
    n(
        "job application",
        ("Talent Team", "careers@litware.com"),
        "We received your application (Req 482913)",
        "Hi Ada,\n\nThanks for applying to Senior Engineer (Req 482913). Our team reviews every application and will be in touch within 10 business days.\n\nApplication ID 2026-0048291",
    ),
    n(
        "support ticket",
        ("Support", "support@northwind.com"),
        "[Ticket #730184] Re: Cannot export report",
        "Hi Ada,\n\nThanks for contacting Northwind support. Your ticket number is 730184. An agent will reply within 24 hours.\n\nPlease do not share passwords or verification codes in this ticket.",
    ),
    n(
        "sms-style marketing short code",
        ("Deals", "sms-gateway@deals.example"),
        "Flash sale",
        "FLASH SALE: 50% off sitewide today only. Shop now. Reply STOP to 48291 to opt out.",
    ),
    n(
        "product code listing",
        ("IKEA", "noreply@ikea.example"),
        "Your shopping list",
        "Shopping list\n\nBILLY bookcase, white — article number 002.638.50 — $69.99\nKALLAX shelf unit — product code 80275887 — $89.99\n\nStore: Emeryville. Aisle 12, bin 34.",
    ),
    n(
        "utility bill",
        ("City Power & Light", "billing@citypowerlight.com"),
        "Your bill is ready",
        "Account number: 4829137501\nAmount due: $84.17\nDue date: April 3, 2026\nUsage: 412 kWh\n\nPay by phone: 800-555-0188. Access code for the automated line: your ZIP code.",
    ),
    n(
        "insurance policy",
        ("Humongous Insurance", "service@humongousinsurance.com"),
        "Policy 20481739 renewal",
        "Your policy 20481739 renews on 04/01/2026. Premium: $1,128.00. Claim number 7738291 was closed.",
    ),
    n(
        "event ticket",
        ("Ticketing", "tickets@events.example"),
        "Your tickets for Friday",
        "Order 48291037\n2 × General Admission\nSection 104, Row 12, Seats 7-8\nBarcode 482913750164\nDoors 1900, show 2000.\nEntry code: 5538",
    ),
    n(
        "verification completed, no code",
        ("Coinbase", "no-reply@coinbase.com"),
        "Identity verification complete",
        "Your identity verification is complete. You can now trade up to $25,000 per week.\n\nReference 8827361120. This message was sent on 2026-03-12 at 10:41.",
    ),
    n(
        "backup codes mention with year",
        ("Atlassian", "noreply@id.atlassian.com"),
        "Your recovery key was regenerated",
        "A new recovery key for two-step verification was generated on 12 March 2026. Your previous key no longer works. Store the new key from your account settings in a safe place.",
    ),
    n(
        "german order",
        ("Beispiel Shop", "bestellung@beispielshop.de"),
        "Ihre Bestellung 482913",
        "Vielen Dank für Ihre Bestellung!\n\nBestellnummer: 482913\nKundennummer: 204817\nRechnungsbetrag: 129,99 €\nLieferung an: Hauptstraße 12, 10115 Berlin\n\nRabattcode für Ihren nächsten Einkauf: DANKE10",
    ),
    n(
        "french delivery",
        ("Colissimo", "noreply@colissimo.example"),
        "Votre colis arrive demain",
        "Bonjour,\n\nVotre colis n° 6A04829175538 sera livré demain.\n\nCode de retrait : 583920\nCommande 73920154 — Livraison à 75002 Paris",
    ),
    n(
        "spanish invoice",
        ("Ejemplo Energía", "facturas@ejemplo.es"),
        "Tu factura de marzo",
        "Hola Ada:\n\nYa tienes disponible tu factura n.º 204817395 por importe de 84,17 €.\n\nNúmero de contrato: 73920154\nCódigo de cliente: 482913",
    ),
    n(
        "japanese order",
        ("サンプルストア", "order@sample.co.jp"),
        "ご注文ありがとうございます",
        "ご注文番号：482913750\n合計金額：12,800円\nお届け予定日：2026年3月14日\nお問い合わせ電話番号：0312345678",
    ),
    n(
        "chinese order",
        ("示例商城", "order@shili.cn"),
        "订单已发货",
        "您的订单 482913750164 已发货。\n快递单号：SF1048291755\n实付金额：¥268.00\n客服电话：4008123456",
    ),
    n(
        "empty mail with keyword subject only",
        ("Wingtip", "auth@wingtip.app"),
        "About verification codes",
        "We never ask for your verification code by phone. If someone calls you claiming to be from Wingtip, hang up and call us on 800-555-0173. Updated policy effective 2026.",
    ),
    n(
        "code word in prose with unrelated number",
        ("Ada", "ada@example.org"),
        "that bug",
        "I think the code path that handles retries is wrong. It fails after 10000 iterations, see line 4821 in sync.rs. The error code is 1205.",
    ),
    n(
        "long numeric id next to code word",
        ("Notifier", "noreply@notifier.example"),
        "Export finished",
        "Your export finished. Download code samples from the dashboard. Export 20260312174455 contained 482913 rows.",
    ),
];

fn input<'a>(from: (&'a str, &'a str), subject: &'a str, body: &'a str) -> OtpInput<'a> {
    OtpInput {
        from_name: Some(from.0),
        from_email: from.1,
        subject,
        plain: Some(body),
        html_text: None,
        snippet: "",
    }
}

#[test]
fn positives_are_detected_with_confidence() {
    let extractor = Extractor::new();
    let threshold = OtpConfig::default().min_confidence;
    let mut failures = Vec::new();
    for case in POSITIVES {
        match extractor.detect(&input(case.from, case.subject, case.body)) {
            None => failures.push(format!("{}: nothing detected", case.name)),
            Some(found) => {
                if found.code != case.code {
                    // The corpus is synthetic, so printing is fine here.
                    failures.push(format!(
                        "{}: expected {} but got {} (confidence {})",
                        case.name, case.code, found.code, found.confidence
                    ));
                } else if found.confidence < threshold {
                    failures.push(format!(
                        "{}: confidence {} is below {}",
                        case.name, found.confidence, threshold
                    ));
                }
                if let Some(service) = case.service
                    && found.service.as_deref() != Some(service)
                {
                    failures.push(format!(
                        "{}: service {:?}, expected {service}",
                        case.name, found.service
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} positives failed:\n{}",
        failures.len(),
        POSITIVES.len(),
        failures.join("\n")
    );
}

#[test]
fn negatives_yield_nothing() {
    let extractor = Extractor::new();
    let mut failures = Vec::new();
    for case in NEGATIVES {
        if let Some(found) = extractor.detect(&input(case.from, case.subject, case.body)) {
            failures.push(format!(
                "{}: false positive {} (confidence {})",
                case.name, found.code, found.confidence
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} negatives produced a code:\n{}",
        failures.len(),
        NEGATIVES.len(),
        failures.join("\n")
    );
}

/// The same mails must behave the same when the text arrives through the
/// HTML-derived field or only as the snippet.
#[test]
fn positives_are_found_in_html_text_and_snippet_too() {
    let extractor = Extractor::new();
    for case in POSITIVES {
        let via_html = OtpInput {
            from_name: Some(case.from.0),
            from_email: case.from.1,
            subject: case.subject,
            plain: Some("This message requires an HTML mail client."),
            html_text: Some(case.body),
            snippet: "",
        };
        let found = extractor.detect(&via_html);
        assert_eq!(
            found.as_ref().map(|c| c.code.as_str()),
            Some(case.code),
            "{} via html_text",
            case.name
        );
        let via_snippet = OtpInput {
            from_name: Some(case.from.0),
            from_email: case.from.1,
            subject: case.subject,
            plain: None,
            html_text: None,
            snippet: case.body,
        };
        let found = extractor.detect(&via_snippet);
        assert_eq!(
            found.as_ref().map(|c| c.code.as_str()),
            Some(case.code),
            "{} via snippet",
            case.name
        );
    }
}

/// Every detected code can be stripped from its mail again (`otp::redact`),
/// and the compact code contains no separators.
#[test]
fn detected_codes_can_be_redacted_from_their_mail() {
    let extractor = Extractor::new();
    for case in POSITIVES {
        let found = extractor
            .detect(&input(case.from, case.subject, case.body))
            .unwrap_or_else(|| panic!("{}", case.name));
        assert!(
            found.code.chars().all(|c| c.is_ascii_alphanumeric()),
            "{}: compact code has separators",
            case.name
        );
        assert!((4..=10).contains(&found.code.len()), "{}", case.name);
        let redacted_subject = redact(case.subject, &found);
        let redacted_body = redact(case.body, &found);
        // After redaction the extractor must not find the same code again.
        let again = extractor.detect(&input(case.from, &redacted_subject, &redacted_body));
        assert_ne!(
            again.map(|c| c.code),
            Some(found.code.clone()),
            "{}: code survives redaction",
            case.name
        );
    }
}

/// Hostile or degenerate input must be handled quickly and without panics.
#[test]
fn hostile_input_is_safe_and_fast() {
    let extractor = Extractor::new();
    let long_digits = "1".repeat(200_000);
    let many_codes = "code 123456 ".repeat(20_000);
    let nested = "((((((((((".repeat(20_000);
    let unicode = "验证码１２３４５６\u{200b}".repeat(10_000);
    let spaced = "1 ".repeat(100_000);
    let cases = [
        long_digits.as_str(),
        many_codes.as_str(),
        nested.as_str(),
        unicode.as_str(),
        spaced.as_str(),
        "",
        "\u{0}\u{1}\u{2}",
        "code:",
        "code: -",
        "verification code \u{ffff}",
    ];
    let started = std::time::Instant::now();
    for text in cases {
        let _ = extractor.detect(&OtpInput {
            from_name: Some(text),
            from_email: text,
            subject: text,
            plain: Some(text),
            html_text: Some(text),
            snippet: text,
        });
    }
    // Generous bound for a debug build on a loaded machine; the point is
    // that nothing here is quadratic.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
}

/// Budget from the architecture: well under a millisecond per message in a
/// release build. Debug builds get a looser bound.
#[test]
fn typical_message_is_fast() {
    let extractor = Extractor::new();
    let started = std::time::Instant::now();
    let mut detected = 0;
    let rounds = 20;
    for _ in 0..rounds {
        for case in POSITIVES {
            if extractor
                .detect(&input(case.from, case.subject, case.body))
                .is_some()
            {
                detected += 1;
            }
        }
        for case in NEGATIVES {
            let _ = extractor.detect(&input(case.from, case.subject, case.body));
        }
    }
    assert_eq!(detected, rounds * POSITIVES.len());
    let per_message = started.elapsed() / (rounds * (POSITIVES.len() + NEGATIVES.len())) as u32;
    let budget = if cfg!(debug_assertions) {
        std::time::Duration::from_millis(20)
    } else {
        std::time::Duration::from_millis(1)
    };
    assert!(per_message < budget, "{per_message:?} per message");
}

#[test]
fn corpus_is_large_enough_to_mean_something() {
    assert!(POSITIVES.len() >= 90, "{}", POSITIVES.len());
    assert!(NEGATIVES.len() >= 70, "{}", NEGATIVES.len());
}
