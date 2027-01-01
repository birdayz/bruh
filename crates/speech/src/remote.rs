//! A speech server speaking OpenAI's `/v1/audio/transcriptions`: whisper.cpp's
//! `whisper-server`, speaches, OpenAI, Groq, or another bruh (`bruh web`).
//! Each pass of the live loop is one request.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::{Recognizer, Segment, Server};

pub struct Remote {
    server: Server,
    client: reqwest::blocking::Client,
    hops: u32,
}

/// Bruh hosts a request passed through, so a loop of forwarding hosts ends.
pub const HOPS_HEADER: &str = "x-bruh-speech-hops";

impl Remote {
    pub fn new(server: Server) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .use_rustls_tls()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            server,
            client,
            hops: 0,
        })
    }
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    text: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    segments: Vec<ResponseSegment>,
}

#[derive(Deserialize)]
struct ResponseSegment {
    start: f64,
    end: f64,
    text: String,
}

/// Whisper's languages: code and the name servers report (whisper.cpp's `g_lang`).
const LANGUAGES: &[(&str, &str)] = &[
    ("en", "english"),
    ("zh", "chinese"),
    ("de", "german"),
    ("es", "spanish"),
    ("ru", "russian"),
    ("ko", "korean"),
    ("fr", "french"),
    ("ja", "japanese"),
    ("pt", "portuguese"),
    ("tr", "turkish"),
    ("pl", "polish"),
    ("ca", "catalan"),
    ("nl", "dutch"),
    ("ar", "arabic"),
    ("sv", "swedish"),
    ("it", "italian"),
    ("id", "indonesian"),
    ("hi", "hindi"),
    ("fi", "finnish"),
    ("vi", "vietnamese"),
    ("he", "hebrew"),
    ("uk", "ukrainian"),
    ("el", "greek"),
    ("ms", "malay"),
    ("cs", "czech"),
    ("ro", "romanian"),
    ("da", "danish"),
    ("hu", "hungarian"),
    ("ta", "tamil"),
    ("no", "norwegian"),
    ("th", "thai"),
    ("ur", "urdu"),
    ("hr", "croatian"),
    ("bg", "bulgarian"),
    ("lt", "lithuanian"),
    ("la", "latin"),
    ("mi", "maori"),
    ("ml", "malayalam"),
    ("cy", "welsh"),
    ("sk", "slovak"),
    ("te", "telugu"),
    ("fa", "persian"),
    ("lv", "latvian"),
    ("bn", "bengali"),
    ("sr", "serbian"),
    ("az", "azerbaijani"),
    ("sl", "slovenian"),
    ("kn", "kannada"),
    ("et", "estonian"),
    ("mk", "macedonian"),
    ("br", "breton"),
    ("eu", "basque"),
    ("is", "icelandic"),
    ("hy", "armenian"),
    ("ne", "nepali"),
    ("mn", "mongolian"),
    ("bs", "bosnian"),
    ("kk", "kazakh"),
    ("sq", "albanian"),
    ("sw", "swahili"),
    ("gl", "galician"),
    ("mr", "marathi"),
    ("pa", "punjabi"),
    ("si", "sinhala"),
    ("km", "khmer"),
    ("sn", "shona"),
    ("yo", "yoruba"),
    ("so", "somali"),
    ("af", "afrikaans"),
    ("oc", "occitan"),
    ("ka", "georgian"),
    ("be", "belarusian"),
    ("tg", "tajik"),
    ("sd", "sindhi"),
    ("gu", "gujarati"),
    ("am", "amharic"),
    ("yi", "yiddish"),
    ("lo", "lao"),
    ("uz", "uzbek"),
    ("fo", "faroese"),
    ("ht", "haitian creole"),
    ("ps", "pashto"),
    ("tk", "turkmen"),
    ("nn", "nynorsk"),
    ("mt", "maltese"),
    ("sa", "sanskrit"),
    ("lb", "luxembourgish"),
    ("my", "myanmar"),
    ("bo", "tibetan"),
    ("tl", "tagalog"),
    ("mg", "malagasy"),
    ("as", "assamese"),
    ("tt", "tatar"),
    ("haw", "hawaiian"),
    ("ln", "lingala"),
    ("ha", "hausa"),
    ("ba", "bashkir"),
    ("jw", "javanese"),
    ("su", "sundanese"),
    ("yue", "cantonese"),
];

/// A language as servers name it ("de", or "german") as Whisper's code.
pub fn language_code(name: &str) -> Option<String> {
    let name = name.trim().to_lowercase();
    LANGUAGES
        .iter()
        .find(|(code, full)| *code == name || *full == name)
        .map(|(code, _)| code.to_string())
}

impl Remote {
    fn request(
        &self,
        audio: &[f32],
        language: Option<&str>,
        candidates: &[String],
        prompt: &str,
        careful: bool,
    ) -> Result<(Vec<Segment>, Option<String>)> {
        let mut form = reqwest::blocking::multipart::Form::new()
            .part(
                "file",
                reqwest::blocking::multipart::Part::bytes(crate::wav::encode(audio))
                    .file_name("audio.wav")
                    .mime_str("audio/wav")?,
            )
            .text("model", self.server.model.clone())
            .text("response_format", "verbose_json")
            .text("temperature", "0");
        // whisper.cpp's and bruh's name for "no fallback": live passes are fast and rough.
        if !careful {
            form = form.text("temperature_inc", "0");
        }
        if let Some(language) = language {
            form = form.text("language", language.to_string());
        } else if !candidates.is_empty() {
            // bruh's own: detect only among these. Other servers ignore it.
            form = form.text("languages", candidates.join(","));
        }
        if !prompt.is_empty() {
            form = form.text("prompt", prompt.to_string());
        }
        let mut request = self
            .client
            .post(&self.server.url)
            .header(HOPS_HEADER, self.hops.to_string())
            .multipart(form);
        if let Some(key) = &self.server.api_key {
            request = request.bearer_auth(key);
        }
        let response = request
            .send()
            .with_context(|| format!("the speech server {}", self.server.url))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().unwrap_or_default();
            bail!(
                "the speech server {} answered {status}: {}",
                self.server.url,
                body.trim().chars().take(300).collect::<String>()
            );
        }
        let body: Response = response.json().with_context(|| {
            format!(
                "the speech server {} sent no transcription",
                self.server.url
            )
        })?;
        let to_samples = |seconds: f64| (seconds.max(0.0) * crate::RATE as f64) as usize;
        let segments = if body.segments.is_empty() {
            vec![Segment {
                start: 0,
                end: audio.len(),
                text: body.text,
            }]
        } else {
            body.segments
                .into_iter()
                .map(|s| Segment {
                    start: to_samples(s.start),
                    end: to_samples(s.end),
                    text: s.text,
                })
                .collect()
        };
        let detected = language
            .map(str::to_string)
            .or_else(|| body.language.as_deref().and_then(language_code));
        Ok((segments, detected))
    }
}

impl Recognizer for Remote {
    fn set_hops(&mut self, hops: u32) {
        self.hops = hops;
    }

    fn detect(&mut self, _: &[f32], _: &[String]) -> Result<Option<String>> {
        // Detection comes with the transcription: see `transcribe_auto`.
        Ok(None)
    }

    fn transcribe(
        &mut self,
        audio: &[f32],
        language: Option<&str>,
        prompt: &str,
        careful: bool,
    ) -> Result<Vec<Segment>> {
        Ok(self.request(audio, language, &[], prompt, careful)?.0)
    }

    fn transcribe_auto(
        &mut self,
        audio: &[f32],
        language: Option<&str>,
        candidates: &[String],
        prompt: &str,
        careful: bool,
    ) -> Result<(Vec<Segment>, Option<String>)> {
        let (segments, detected) = self.request(audio, language, candidates, prompt, careful)?;
        // A server that ignored the candidates and heard another language:
        // ask again in the likeliest one bruh was told to expect.
        match &detected {
            Some(found)
                if language.is_none() && !candidates.is_empty() && !candidates.contains(found) =>
            {
                let first = candidates[0].clone();
                let (segments, _) = self.request(audio, Some(&first), &[], prompt, careful)?;
                Ok((segments, Some(first)))
            }
            _ => Ok((segments, detected)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    /// A whole request, with a sized or a chunked body.
    fn read_request(stream: &std::net::TcpStream) -> String {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        let mut length = None;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                length = Some(v.trim().parse().unwrap());
            }
            head.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        let body = match length {
            Some(n) => {
                let mut body = vec![0; n];
                reader.read_exact(&mut body).unwrap();
                body
            }
            None => {
                let mut body = vec![];
                loop {
                    let mut size = String::new();
                    reader.read_line(&mut size).unwrap();
                    let n = usize::from_str_radix(size.trim(), 16).unwrap();
                    let mut chunk = vec![0; n + 2];
                    reader.read_exact(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..n]);
                }
                body
            }
        };
        head + &String::from_utf8_lossy(&body)
    }

    /// One canned HTTP response; returns what the request said.
    fn serve(
        status: &'static str,
        reply: &'static str,
    ) -> (String, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/v1/audio/transcriptions",
            listener.local_addr().unwrap()
        );
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&stream);
            write!(stream, "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).unwrap();
            request
        });
        (url, handle)
    }

    #[test]
    fn a_pass_is_one_standard_request_and_openai_language_names_are_understood() {
        let (url, seen) = serve(
            "200 OK",
            r#"{"text":" Hallo Welt.","language":"german","segments":[{"id":0,"start":0.0,"end":1.5,"text":" Hallo Welt."}]}"#,
        );
        let mut remote = Remote::new(Server {
            url,
            model: "whisper-1".into(),
            api_key: Some("sekret".into()),
            key_source: None,
        })
        .unwrap();
        let audio = vec![0.1; 16_000];
        let (segments, language) = remote
            .transcribe_auto(&audio, None, &["de".into(), "en".into()], "Vorher.", false)
            .unwrap();
        assert_eq!(language.as_deref(), Some("de"));
        assert_eq!(
            segments,
            [Segment {
                start: 0,
                end: 24_000,
                text: " Hallo Welt.".into()
            }]
        );
        let request = seen.join().unwrap();
        assert!(
            request.starts_with("POST /v1/audio/transcriptions"),
            "{request}"
        );
        assert!(
            request
                .to_lowercase()
                .contains("authorization: bearer sekret")
        );
        assert!(request.to_lowercase().contains("x-bruh-speech-hops: 0"));
        for field in [
            "name=\"file\"",
            "name=\"model\"",
            "verbose_json",
            "name=\"languages\"",
            "de,en",
            "Vorher.",
            "name=\"temperature_inc\"",
        ] {
            assert!(request.contains(field), "{field} missing");
        }
    }

    #[test]
    fn a_server_answering_an_error_says_so() {
        let (url, _seen) = serve("401 Unauthorized", "nope");
        let mut remote = Remote::new(Server {
            url,
            model: "m".into(),
            api_key: None,
            key_source: None,
        })
        .unwrap();
        let error = remote
            .transcribe(&[0.0; 16_000], Some("de"), "", true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("401") && error.contains("nope"), "{error}");
    }

    #[test]
    fn language_names() {
        assert_eq!(language_code("de").as_deref(), Some("de"));
        assert_eq!(language_code("German").as_deref(), Some("de"));
        assert_eq!(language_code("english").as_deref(), Some("en"));
        assert_eq!(language_code("klingon"), None);
    }
}
