//! Chat prompt templates.
//!
//! GGUF files carry a Jinja chat template; CompuShare does not run Jinja, so
//! it ships the common formats and picks one from the model name (override
//! with `chat_template` in the config).

use serde::{Deserialize, Serialize};

/// A chat message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// `system`, `user` or `assistant`.
    pub role: String,
    /// Text.
    pub content: String,
}

/// Supported prompt formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatTemplate {
    /// `<|im_start|>role\n...<|im_end|>` (Qwen, many fine-tunes).
    ChatMl,
    /// Llama 3 header tokens.
    Llama3,
    /// `[INST] ... [/INST]` (Llama 2, Mistral).
    Llama2,
    /// `<|user|>\n...</s>` (Zephyr, TinyLlama chat).
    Zephyr,
    /// Plain `Role: text` lines.
    Plain,
}

impl ChatTemplate {
    /// Guess from a model name.
    pub fn detect(name: &str) -> Self {
        let n = name.to_ascii_lowercase();
        if n.contains("llama-3") || n.contains("llama3") {
            ChatTemplate::Llama3
        } else if n.contains("tinyllama") || n.contains("zephyr") {
            ChatTemplate::Zephyr
        } else if n.contains("mistral") || n.contains("llama-2") || n.contains("llama2") {
            ChatTemplate::Llama2
        } else {
            // Qwen, Hermes, explicit "chatml", and the default.
            ChatTemplate::ChatMl
        }
    }

    /// Parse a config value.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_lowercase().as_str() {
            "chatml" => ChatTemplate::ChatMl,
            "llama3" => ChatTemplate::Llama3,
            "llama2" | "mistral" => ChatTemplate::Llama2,
            "zephyr" | "tinyllama" => ChatTemplate::Zephyr,
            "plain" => ChatTemplate::Plain,
            _ => return None,
        })
    }

    /// Whether the rendered prompt contains special tokens that the
    /// tokenizer must parse.
    pub fn uses_special_tokens(self) -> bool {
        !matches!(self, ChatTemplate::Plain)
    }

    /// Stop strings implied by the format.
    pub fn stops(self) -> Vec<String> {
        match self {
            ChatTemplate::ChatMl => vec!["<|im_end|>".into(), "<|im_start|>".into()],
            ChatTemplate::Llama3 => vec!["<|eot_id|>".into(), "<|start_header_id|>".into()],
            ChatTemplate::Llama2 => vec!["</s>".into(), "[INST]".into()],
            ChatTemplate::Zephyr => vec!["</s>".into(), "<|user|>".into()],
            ChatTemplate::Plain => vec!["\nUser:".into()],
        }
    }

    /// Render messages and open the assistant turn.
    pub fn render(self, messages: &[ChatMessage]) -> String {
        let mut s = String::new();
        match self {
            ChatTemplate::ChatMl => {
                for m in messages {
                    s.push_str(&format!(
                        "<|im_start|>{}\n{}<|im_end|>\n",
                        m.role, m.content
                    ));
                }
                s.push_str("<|im_start|>assistant\n");
            }
            ChatTemplate::Llama3 => {
                for m in messages {
                    s.push_str(&format!(
                        "<|start_header_id|>{}<|end_header_id|>\n\n{}<|eot_id|>",
                        m.role,
                        m.content.trim()
                    ));
                }
                s.push_str("<|start_header_id|>assistant<|end_header_id|>\n\n");
            }
            ChatTemplate::Llama2 => {
                let mut system: Option<&str> = None;
                for m in messages {
                    match m.role.as_str() {
                        "system" => system = Some(&m.content),
                        "assistant" => s.push_str(&format!(" {} </s>", m.content.trim())),
                        _ => {
                            let body = match system.take() {
                                Some(sys) => {
                                    format!("<<SYS>>\n{sys}\n<</SYS>>\n\n{}", m.content.trim())
                                }
                                None => m.content.trim().to_owned(),
                            };
                            s.push_str(&format!("<s>[INST] {body} [/INST]"));
                        }
                    }
                }
            }
            ChatTemplate::Zephyr => {
                for m in messages {
                    s.push_str(&format!("<|{}|>\n{}</s>\n", m.role, m.content));
                }
                s.push_str("<|assistant|>\n");
            }
            ChatTemplate::Plain => {
                for m in messages {
                    let r = match m.role.as_str() {
                        "system" => "System",
                        "assistant" => "Assistant",
                        _ => "User",
                    };
                    s.push_str(&format!("{r}: {}\n", m.content));
                }
                s.push_str("Assistant:");
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msgs() -> Vec<ChatMessage> {
        vec![
            ChatMessage {
                role: "system".into(),
                content: "Be brief.".into(),
            },
            ChatMessage {
                role: "user".into(),
                content: "Hi".into(),
            },
        ]
    }

    #[test]
    fn renders() {
        assert_eq!(
            ChatTemplate::ChatMl.render(&msgs()),
            "<|im_start|>system\nBe brief.<|im_end|>\n<|im_start|>user\nHi<|im_end|>\n<|im_start|>assistant\n"
        );
        assert!(
            ChatTemplate::Llama2
                .render(&msgs())
                .starts_with("<s>[INST] <<SYS>>\nBe brief.\n<</SYS>>\n\nHi [/INST]")
        );
        assert!(
            ChatTemplate::Llama3
                .render(&msgs())
                .ends_with("<|start_header_id|>assistant<|end_header_id|>\n\n")
        );
        assert_eq!(
            ChatTemplate::detect("TinyLlama-1.1B-Chat"),
            ChatTemplate::Zephyr
        );
        assert_eq!(
            ChatTemplate::detect("Meta-Llama-3-8B-Instruct"),
            ChatTemplate::Llama3
        );
        assert_eq!(ChatTemplate::parse("plain"), Some(ChatTemplate::Plain));
    }
}
