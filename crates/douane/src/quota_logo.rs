//! The logo `/v1/quotas` gives with each group, so that a client draws what it
//! receives and knows no provider by itself.
//!
//! A logo is one or two `data:` URLs: the image for a dark background, and the
//! one for a light background when the first would not show there.

use crate::{
    settings::QuotaLogo,
    subscriptions::{BillingApi, SubscriptionProvider},
};
use base64::{Engine, prelude::BASE64_STANDARD};

/// The longest `data:` URL of one image: about 36 KB of picture.
pub const MAX_IMAGE: usize = 48 * 1024;

macro_rules! mark {
    ($file:literal) => {
        mark!($file,)
    };
    ($file:literal, $($dark:literal => $light:literal),*) => {
        Mark {
            svg: include_str!(concat!("../../../dash/src/lib/assets/providers/", $file, ".svg")),
            on_light: &[$(($dark, $light)),*],
        }
    };
}

/// One of the dashboard's marks, drawn for a dark background, and the fills
/// that change on a light one.
struct Mark {
    svg: &'static str,
    on_light: &'static [(&'static str, &'static str)],
}

impl Mark {
    fn logo(&self) -> QuotaLogo {
        let light = self
            .on_light
            .iter()
            .fold(self.svg.to_owned(), |svg, (dark, light)| {
                svg.replace(dark, light)
            });
        QuotaLogo {
            dark: data_url(self.svg),
            light: (light != self.svg).then(|| data_url(&light)),
        }
    }
}

fn data_url(svg: &str) -> String {
    format!(
        "data:image/svg+xml;base64,{}",
        BASE64_STANDARD.encode(svg.trim())
    )
}

pub fn of_provider(provider: SubscriptionProvider) -> Option<QuotaLogo> {
    let mark = match provider {
        SubscriptionProvider::Claude => mark!("claude"),
        SubscriptionProvider::Codex => mark!("codex", "#ffffff" => "#000000"),
        SubscriptionProvider::Gemini => mark!("gemini"),
        SubscriptionProvider::Antigravity => mark!("antigravity-color"),
        SubscriptionProvider::Qwen => mark!("qwen"),
        SubscriptionProvider::Kimi => mark!("kimi", "#fff" => "#000"),
        SubscriptionProvider::Xai => mark!("xai", "#ffffff" => "#0f0f0f"),
        SubscriptionProvider::OpencodeGo => {
            mark!("opencode-go", "#4B4646" => "#CFCECD", "#F1ECEC" => "#211E1E")
        }
        SubscriptionProvider::Copilot => mark!("copilot", "#ffffff" => "#000000"),
        SubscriptionProvider::Meta => mark!("meta"),
        SubscriptionProvider::OpenaiCompatible => return None,
    };
    Some(mark.logo())
}

pub(crate) fn of_api(api: BillingApi) -> Option<QuotaLogo> {
    let mark = match api {
        BillingApi::OpenRouter => mark!("openrouter", "#fff" => "#000"),
        BillingApi::Mistral => mark!("mistral"),
        BillingApi::Nexus => mark!("fireworks", "#fff" => "#5019c5"),
        BillingApi::Refuseless => return None,
    };
    Some(mark.logo())
}

/// Whether this is a `data:` URL of an SVG, PNG or WebP image that is what it
/// says, and no longer than [`MAX_IMAGE`].
pub fn is_image(url: &str) -> bool {
    let Some((kind, data)) = url
        .strip_prefix("data:image/")
        .and_then(|rest| rest.split_once(";base64,"))
    else {
        return false;
    };
    let Ok(bytes) = BASE64_STANDARD.decode(data) else {
        return false;
    };
    url.len() <= MAX_IMAGE
        && match kind {
            // Clients look for the tag near the start only.
            "svg+xml" => {
                let start = &bytes[..bytes.len().min(4096)];
                std::str::from_utf8(&bytes).is_ok() && start.windows(4).any(|tag| tag == b"<svg")
            }
            "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mark_is_a_valid_image_that_shows_on_both_backgrounds() {
        let providers = [
            SubscriptionProvider::Claude,
            SubscriptionProvider::Codex,
            SubscriptionProvider::Gemini,
            SubscriptionProvider::Antigravity,
            SubscriptionProvider::Qwen,
            SubscriptionProvider::Kimi,
            SubscriptionProvider::Xai,
            SubscriptionProvider::OpencodeGo,
            SubscriptionProvider::Copilot,
            SubscriptionProvider::Meta,
        ];
        let apis = [
            BillingApi::OpenRouter,
            BillingApi::Mistral,
            BillingApi::Nexus,
        ];
        let logos = providers.into_iter().map(of_provider);
        for logo in logos.chain(apis.into_iter().map(of_api)) {
            let logo = logo.unwrap();
            let light = logo.light.as_ref().unwrap_or(&logo.dark);
            assert!(is_image(&logo.dark) && is_image(light));
            let svg = BASE64_STANDARD
                .decode(light.rsplit(',').next().unwrap())
                .unwrap();
            let svg = String::from_utf8(svg).unwrap().to_lowercase();
            assert!(!svg.contains("fill=\"#fff"), "{svg}");
        }
        assert_eq!(of_provider(SubscriptionProvider::OpenaiCompatible), None);
        assert_eq!(of_api(BillingApi::Refuseless), None);
    }

    #[test]
    fn an_image_is_what_it_says() {
        let of = |kind: &str, bytes: &[u8]| {
            format!("data:image/{kind};base64,{}", BASE64_STANDARD.encode(bytes))
        };
        let png = b"\x89PNG\r\n\x1a\n rest";
        assert!(is_image(&of("png", png)));
        assert!(is_image(&of("webp", b"RIFF\0\0\0\0WEBPVP8 ")));
        assert!(is_image(&of(
            "svg+xml",
            b"<?xml version=\"1.0\"?><svg></svg>"
        )));
        for bad in [
            of("svg+xml", png),
            of(
                "svg+xml",
                format!("<!--{}--><svg></svg>", "x".repeat(4096)).as_bytes(),
            ),
            of("png", b"<svg></svg>"),
            of("gif", b"GIF89a"),
            "data:image/png;base64,not base64".into(),
            "https://example.com/logo.png".into(),
            of("png", &[&png[..], &vec![0; MAX_IMAGE]].concat()),
        ] {
            assert!(!is_image(&bad), "{}", &bad[..40.min(bad.len())]);
        }
    }
}
