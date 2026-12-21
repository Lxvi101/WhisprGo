use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DictationMode {
    #[default]
    #[serde(rename = "fast")]
    Fast,
    #[serde(rename = "pro")]
    Pro,
    #[serde(rename = "chatGPT")]
    ChatGpt,
}

impl DictationMode {
    pub const ALL: [Self; 3] = [Self::Fast, Self::Pro, Self::ChatGpt];

    pub fn title(self) -> &'static str {
        match self {
            Self::Fast => "Fast",
            Self::Pro => "Pro",
            Self::ChatGpt => "ChatGPT",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Self::Fast => {
                "Types the transcription immediately. No cleanup model or context reading."
            }
            Self::Pro => "Polishes dictation with the Pro engine selected in Settings.",
            Self::ChatGpt => {
                "Sends the recording to ChatGPT with your ChatGPT sign-in. No API key or local model."
            }
        }
    }

    /// The mode the switch shortcut moves to next.
    pub fn next(self) -> Self {
        let index = Self::ALL.iter().position(|mode| *mode == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Pro => "pro",
            Self::ChatGpt => "chatgpt",
        }
    }

    /// Parses CLI spellings such as `fast`, `pro`, `chatgpt`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "fast" => Some(Self::Fast),
            "pro" => Some(Self::Pro),
            "chatgpt" | "chat-gpt" | "chat_gpt" => Some(Self::ChatGpt),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProModeEngine {
    #[default]
    #[serde(rename = "instruct")]
    Instruct,
    #[serde(rename = "geminiTranscribe")]
    GeminiTranscribe,
}

impl ProModeEngine {
    pub const ALL: [Self; 2] = [Self::Instruct, Self::GeminiTranscribe];

    pub fn title(self) -> &'static str {
        match self {
            Self::Instruct => "Instruct Pro",
            Self::GeminiTranscribe => "Gemini 3.5 Transcribe",
        }
    }

    pub fn short_title(self) -> &'static str {
        match self {
            Self::Instruct => "Instruct",
            Self::GeminiTranscribe => "Gemini 3.5",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Self::Instruct => {
                "Transcribes with the selected Fast model, then GPT-5.6 Luna removes fillers and false starts using your profile and nearby text."
            }
            Self::GeminiTranscribe => {
                "Sends the audio directly to Gemini Smart transcription in one pass, with names and technical terms supplied as vocabulary hints."
            }
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "instruct" | "instruct-pro" => Some(Self::Instruct),
            "gemini" | "gemini-transcribe" | "geminitranscribe" => Some(Self::GeminiTranscribe),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_fast_pro_chatgpt() {
        assert_eq!(DictationMode::Fast.next(), DictationMode::Pro);
        assert_eq!(DictationMode::Pro.next(), DictationMode::ChatGpt);
        assert_eq!(DictationMode::ChatGpt.next(), DictationMode::Fast);
    }

    #[test]
    fn serializes_like_the_mac_app() {
        assert_eq!(
            serde_json::to_string(&DictationMode::ChatGpt).unwrap(),
            "\"chatGPT\""
        );
        assert_eq!(
            serde_json::to_string(&ProModeEngine::GeminiTranscribe).unwrap(),
            "\"geminiTranscribe\""
        );
    }
}
