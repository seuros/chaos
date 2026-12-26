//! Adapt OpenAI Decisions to the same typed judgments and validation as System One.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Answer, JevError, Question, Questions, SystemOneRequest, SystemOneResponse, Usage};

pub const OPENAI_MODEL: &str = "gpt-6-luna";

#[cfg(test)]
mod tests;

pub(super) fn request(body: &SystemOneRequest) -> Value {
    let questions: Vec<_> = body
        .questions
        .iter()
        .map(|(name, question)| match question {
            Question::Noul {
                instructions,
                criteria,
            } => {
                let instructions = match criteria {
                    Some(c) => format!("{instructions}\nTrue: {}\nFalse: {}", c.yes, c.no),
                    None => instructions.clone(),
                };
                json!({"type":"predicate", "name":name, "instructions":instructions})
            }
            Question::Choice {
                instructions,
                criteria,
            } => {
                let choices: Vec<_> = criteria
                    .iter()
                    .map(|(value, description)| {
                        let mut choice = json!({"value":value});
                        if let Some(text) = description {
                            choice["description"] = json!(text);
                        }
                        choice
                    })
                    .collect();
                json!({
                    "type": "choice",
                    "name": name,
                    "instructions": instructions,
                    "choices": choices,
                })
            }
            Question::Score {
                instructions,
                criteria,
            } => {
                let levels: Vec<_> = criteria.iter().enumerate().map(|(index, text)| {
                    json!({"label":format!("Level {index}"), "description":text})
                }).collect();
                json!({"type":"score", "name":name, "instructions":instructions, "levels":levels})
            }
        })
        .collect();
    json!({
        "model": body.model,
        "input": [{"role":"user", "content":[{"type":"input_json", "data":body.state}]}],
        "questions": questions,
    })
}

#[derive(Deserialize)]
pub(super) struct Decision {
    model: String,
    answers: Vec<NamedAnswer>,
    #[serde(default)]
    usage: Usage,
}

#[derive(Deserialize)]
struct NamedAnswer {
    name: String,
    #[serde(flatten)]
    answer: DecisionAnswer,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum DecisionAnswer {
    Predicate {
        probability: f64,
    },
    Choice {
        choice: String,
        confidence: f64,
        probabilities: Vec<Probability<String>>,
    },
    Score {
        score: f64,
        confidence: f64,
        probabilities: Vec<Probability<usize>>,
    },
    Refusal,
}

#[derive(Deserialize)]
struct Probability<T> {
    value: T,
    probability: f64,
}

fn distribution<T: ToString>(
    entries: Vec<Probability<T>>,
) -> Result<BTreeMap<String, f64>, JevError> {
    let mut result = BTreeMap::new();
    for entry in entries {
        if result
            .insert(entry.value.to_string(), entry.probability)
            .is_some()
        {
            return Err(JevError::Decode("duplicate decision probability".into()));
        }
    }
    if (result.values().sum::<f64>() - 1.0).abs() > 0.01 {
        return Err(JevError::Decode(
            "invalid decision probability total".into(),
        ));
    }
    Ok(result)
}

impl Decision {
    pub(super) fn normalize(self, questions: &Questions) -> Result<SystemOneResponse, JevError> {
        let mut answers = BTreeMap::new();
        for NamedAnswer { name, answer } in self.answers {
            if !questions.contains_key(&name) || answers.contains_key(&name) {
                return Err(JevError::Decode(
                    "unexpected or duplicate decision answer".into(),
                ));
            }
            let answer = match answer {
                DecisionAnswer::Predicate { probability } => Answer::Noul { noul: probability },
                DecisionAnswer::Choice {
                    choice,
                    confidence,
                    probabilities,
                } => Answer::Choice {
                    choice,
                    confidence,
                    probabilities: distribution(probabilities)?,
                },
                DecisionAnswer::Score {
                    score,
                    confidence,
                    probabilities,
                } => Answer::Score {
                    score,
                    confidence,
                    probabilities: distribution(probabilities)?,
                    legend: BTreeMap::new(),
                },
                DecisionAnswer::Refusal => return Err(JevError::Decode("decision refused".into())),
            };
            answers.insert(name, answer);
        }
        Ok(SystemOneResponse {
            model: self.model,
            answers,
            usage: self.usage,
        })
    }
}
