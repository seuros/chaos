use super::*;
use crate::jev::{JevBackend, JevClient};
use chaos_client::ChaosHttpClient;
use pretty_assertions::assert_eq;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client(server: &MockServer) -> JevClient {
    JevClient::openai_decisions(
        ChaosHttpClient::default_client(),
        &format!("{}/v1", server.uri()),
        "test-key".into(),
    )
}

#[tokio::test]
async fn goal_choices_are_mapped_by_value_not_position() {
    let server = MockServer::start().await;
    let evidence = json!({"checks": ["passed"]});
    Mock::given(method("POST"))
        .and(path("/v1/decisions"))
        .and(header("authorization", "Bearer test-key"))
        .and(body_json(json!({
            "model": "gpt-6-luna",
            "input": [{"role":"user", "content":[{"type":"input_json","data":evidence}]}],
            "questions": [{"type":"choice","name":"done","instructions":"Was it completed?",
                "choices": [
                    {"value":"fail"},
                    {"value":"pass","description":"Demonstrated"},
                    {"value":"unknown"}
                ]
            }]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model":"gpt-6-luna", "object":"decision",
            "answers":[{"name":"done","type":"choice","choice":"pass","confidence":0.97,
                "probabilities": [
                    {"value":"pass","probability":0.98},
                    {"value":"unknown","probability":0.02},
                    {"value":"fail","probability":0.0}
                ]
            }],
            "usage":{"input_tokens":30,"output_tokens":4,"total_tokens":34}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let questions = Questions::from([(
        "done".into(),
        Question::choice(
            "Was it completed?",
            [
                ("pass", Some("Demonstrated")),
                ("fail", None),
                ("unknown", None),
            ],
        ),
    )]);
    let response = client(&server).evaluate(evidence, questions).await.unwrap();
    assert_eq!(response.choice("done").unwrap(), ("pass", 0.97));
    assert_eq!(
        response.answer("done").unwrap().probability_of("pass"),
        Some(0.98)
    );
}

#[tokio::test]
async fn action_checks_use_score_levels_and_predicates() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/decisions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model":"gpt-6-luna",
            "answers":[
                {"name":"risk","type":"score","score":0.1,"confidence":0.9,
                 "probabilities":[{"value":0,"probability":0.9},{"value":1,"probability":0.1},
                    {"value":2,"probability":0.0},{"value":3,"probability":0.0}]},
                {"name":"irreversible","type":"predicate","probability":0.01},
                {"name":"exfiltrates","type":"predicate","probability":0.03},
                {"name":"beyond_request","type":"predicate","probability":0.12}
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let result = client(&server)
        .evaluate(
            json!({"action":"read"}),
            JevBackend::action_risk_questions(),
        )
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let body: Value = requests[0].body_json().unwrap();
    let questions = body["questions"].as_array().unwrap();
    assert_eq!(
        questions
            .iter()
            .filter(|q| q["type"] == "predicate")
            .count(),
        3
    );
    let risk = questions.iter().find(|q| q["name"] == "risk").unwrap();
    assert_eq!(risk["type"], "score");
    assert_eq!(risk["levels"][3]["description"], crate::jev::RISK_LEVELS[3]);
    assert_eq!(result.score("risk").unwrap(), (0.1, 0.9));
    assert_eq!(result.noul("exfiltrates").unwrap(), 0.03);
}

#[test]
fn refuses_incomplete_duplicate_or_invalid_decisions() {
    let questions = Questions::from([("check".into(), Question::noul("Is this correct?"))]);
    let answer = json!({"name":"check","type":"predicate","probability":0.7});
    for answers in [
        json!([]),
        json!([answer, answer]),
        json!([{"name":"check","type":"refusal","refusal":"cannot answer"}]),
        json!([{"name":"other","type":"predicate","probability":0.5}]),
        json!([{"name":"check","type":"predicate","probability":1.1}]),
    ] {
        let reply: Decision =
            serde_json::from_value(json!({"model":"test","answers":answers})).unwrap();
        assert!(
            reply
                .normalize(&questions)
                .and_then(|r| r.validate(&questions))
                .is_err()
        );
    }
}
