//! `multipart/form-data` bodies built in memory, byte for byte like the Mac
//! app's, with a known length (no chunked transfer encoding).

use crate::upload::AudioUpload;

pub(crate) struct Multipart {
    boundary: String,
    body: Vec<u8>,
}

impl Multipart {
    /// `prefix` names the client, such as `WhisprGo` or `WhisprGo-ChatGPT`.
    pub(crate) fn new(prefix: &str, capacity: usize) -> Self {
        let boundary = format!(
            "{prefix}-{}",
            uuid::Uuid::new_v4().to_string().to_uppercase()
        );
        Self {
            boundary,
            body: Vec::with_capacity(capacity + 512),
        }
    }

    pub(crate) fn field(mut self, name: &str, value: &str) -> Self {
        self.body
            .extend_from_slice(format!("--{}\r\n", self.boundary).as_bytes());
        self.body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        self.body.extend_from_slice(value.as_bytes());
        self.body.extend_from_slice(b"\r\n");
        self
    }

    pub(crate) fn file(mut self, name: &str, audio: &AudioUpload) -> Self {
        self.body
            .extend_from_slice(format!("--{}\r\n", self.boundary).as_bytes());
        self.body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{name}\"; filename=\"{}\"\r\n",
                audio.file_name
            )
            .as_bytes(),
        );
        self.body
            .extend_from_slice(format!("Content-Type: {}\r\n\r\n", audio.mime).as_bytes());
        self.body.extend_from_slice(&audio.bytes);
        self.body.extend_from_slice(b"\r\n");
        self
    }

    /// Returns the `Content-Type` header value and the body.
    pub(crate) fn finish(mut self) -> (String, Vec<u8>) {
        self.body
            .extend_from_slice(format!("--{}--\r\n", self.boundary).as_bytes());
        (
            format!("multipart/form-data; boundary={}", self.boundary),
            self.body,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::Multipart;
    use crate::upload::AudioUpload;

    #[test]
    fn body_matches_the_mac_layout() {
        let audio = AudioUpload {
            bytes: b"DATA".to_vec(),
            mime: "audio/mpeg",
            file_name: "dictation.mp3",
        };
        let multipart = Multipart::new("WhisprGo", 4);
        let boundary = multipart.boundary.clone();
        let (content_type, body) = multipart
            .field("model", "gpt-transcribe")
            .file("file", &audio)
            .finish();
        assert_eq!(
            content_type,
            format!("multipart/form-data; boundary={boundary}")
        );
        let expected = format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-transcribe\r\n\
             --{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"dictation.mp3\"\r\n\
             Content-Type: audio/mpeg\r\n\r\nDATA\r\n--{b}--\r\n",
            b = boundary
        );
        assert_eq!(String::from_utf8(body).unwrap(), expected);
    }
}
