use super::*;

#[test]
fn differing_fields_reports_every_request_field_without_values() {
    let request = BuildRequest {
        derivation_path: b"private-derivation".to_vec(),
        expected_outputs: vec![],
        output_authorities: vec![],
        input_sources: vec![b"private-input".to_vec()],
        system: "private-system".to_owned(),
        required_system_features: vec![],
        builder: b"private-builder".to_vec(),
        arguments: vec![b"private-argument".to_vec()],
        environment: vec![(b"private-key".to_vec(), b"private-value".to_vec())],
    };
    assert!(request.differing_fields(Some(&request)).is_empty());
    assert_eq!(request.differing_fields(None), ["build_request"]);
    for field in [
        "derivation_path",
        "expected_outputs",
        "output_authorities",
        "input_sources",
        "system",
        "required_system_features",
        "builder",
        "arguments",
        "environment",
    ] {
        let mut persisted = serde_json::to_value(&request).unwrap();
        persisted[field] = match field {
            "system" => serde_json::json!("different"),
            "expected_outputs" => serde_json::to_value([(b"out", b"private-output")]).unwrap(),
            "output_authorities" => serde_json::to_value([OutputAuthority {
                name: b"out".to_vec(),
                path: b"private-output".to_vec(),
                hash_algorithm: vec![],
                hash: vec![],
            }])
            .unwrap(),
            "required_system_features" => serde_json::json!(["private-feature"]),
            _ => serde_json::json!([]),
        };
        let persisted = serde_json::from_value(persisted).unwrap();
        assert_eq!(request.differing_fields(Some(&persisted)), [field]);
    }
}
