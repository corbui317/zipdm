//! File names. Everything here comes from the server, so none of it is trusted.

/// The name the server suggests (header first, then the link), made safe to create in a folder.
pub fn from_response(response: &reqwest::Response) -> String {
    let suggested = response
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|value| from_header(&String::from_utf8_lossy(value.as_bytes())))
        .filter(|name| !matches!(name.trim(), "" | "." | ".."))
        .unwrap_or_else(|| {
            let last = response.url().path_segments().and_then(|mut s| s.next_back());
            decode(last.unwrap_or_default())
        });
    make_safe(&suggested)
}

fn decode(text: &str) -> String {
    percent_encoding::percent_decode_str(text)
        .decode_utf8_lossy()
        .into_owned()
}

fn from_header(header: &str) -> Option<String> {
    let mut plain = None;
    let mut quoted = false;
    let parameters = header.split(|c| {
        quoted ^= c == '"';
        c == ';' && !quoted
    });
    for parameter in parameters {
        let Some((key, value)) = parameter.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        match key.trim().to_ascii_lowercase().as_str() {
            // RFC 6266: the encoded form wins. shortcut: only UTF-8 is read, add other charsets if a real server needs one.
            "filename*" => {
                if let Some((charset, rest)) = value.split_once('\'') {
                    if charset.eq_ignore_ascii_case("utf-8") {
                        return rest.split_once('\'').map(|(_, name)| decode(name));
                    }
                }
            }
            "filename" => plain = Some(value.to_string()),
            _ => {}
        }
    }
    plain
}

/// Windows rules, applied everywhere so behaviour doesn't depend on where tests run.
fn make_safe(suggested: &str) -> String {
    let last = suggested.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = last
        .chars()
        .map(|c| {
            if c.is_control() || is_direction_mark(c) || "<>:\"|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_end_matches(['.', ' ']);
    if cleaned.is_empty() {
        return "download".to_string();
    }

    let device = cleaned
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let numbered = device.len() > 3
        && (device.starts_with("COM") || device.starts_with("LPT"))
        && matches!(
            &device[3..],
            "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        );
    let reserved = numbered
        || matches!(
            device.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        );
    let mut name = if reserved {
        format!("_{cleaned}")
    } else {
        cleaned.to_string()
    };

    // Leaves room for " (n)" and ".zipdm-part" within the 255-byte limit of common file systems.
    const LONGEST: usize = 200;
    if name.len() > LONGEST {
        let (stem, extension) = split_extension(&name);
        let extension = if extension.len() <= 20 { extension } else { "" };
        let mut end = (LONGEST - extension.len()).min(stem.len());
        while !stem.is_char_boundary(end) {
            end -= 1;
        }
        name = format!("{}{extension}", &stem[..end])
            .trim_end_matches(['.', ' '])
            .to_string();
    }
    name
}

/// Invisible characters that reorder text, used to disguise a file's real extension.
fn is_direction_mark(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Splits "a.tar.gz" into "a.tar" and ".gz". A leading dot is part of the name.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    }
}

/// "file.zip", "file (1).zip", "file (2).zip", ...
pub fn candidates(name: &str) -> impl Iterator<Item = String> + '_ {
    let (stem, extension) = split_extension(name);
    // shortcut: gives up after 10,000 copies of one name; no one has that many.
    std::iter::once(name.to_string()).chain((1..10_000).map(move |n| format!("{stem} ({n}){extension}")))
}
