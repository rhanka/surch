use surch_index::mapping::{AnalyzerName, FieldMapping, FieldType, IndexMapping, MappingError};

#[test]
fn index_mapping_from_properties_value_builds_fields_with_text_default_and_analyzer() {
    let properties = serde_json::json!({
        "title": { "type": "text", "analyzer": "whitespace" },
        "year": { "type": "integer" }
    });

    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping should parse");
    let title = mapping.field("title").expect("title field exists");
    let year = mapping.field("year").expect("year field exists");

    assert_eq!(title.field_type, FieldType::Text);
    assert_eq!(title.analyzer, Some(AnalyzerName::Whitespace));
    assert_eq!(year.field_type, FieldType::Integer);
    assert_eq!(year.analyzer, None);
}

#[test]
fn index_mapping_accepts_short_and_byte_numeric_types() {
    // matchID `deces_index.yml` declares `AGE_DECES` as ES `short`; `byte`
    // is the narrower sibling. Both must parse and round-trip distinctly.
    let properties = serde_json::json!({
        "AGE_DECES": { "type": "short" },
        "tiny": { "type": "byte" }
    });

    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping should parse");
    assert_eq!(
        mapping
            .field("AGE_DECES")
            .expect("AGE_DECES exists")
            .field_type,
        FieldType::Short
    );
    assert_eq!(
        mapping.field("tiny").expect("tiny exists").field_type,
        FieldType::Byte
    );
    assert_eq!(
        mapping.as_value()["properties"]["AGE_DECES"]["type"],
        serde_json::json!("short")
    );
    assert_eq!(
        mapping.as_value()["properties"]["tiny"]["type"],
        serde_json::json!("byte")
    );
}

#[test]
fn index_mapping_preserves_explicit_norms_option() {
    let properties = serde_json::json!({
        "body": { "type": "text", "norms": false }
    });

    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping should parse");
    assert_eq!(
        mapping.as_value()["properties"]["body"]["norms"],
        serde_json::json!(false)
    );
}

#[test]
fn index_mapping_infer_from_document_indexes_scalar_and_array_types() {
    let document = serde_json::json!({
        "title": "Rust Search",
        "stock": 10,
        "meta": { "flag": true },
        "tags": ["a", "b"]
    });

    let mapping = IndexMapping::infer_from_document(&document);
    let title = mapping.field("title").expect("title exists");
    let stock = mapping.field("stock").expect("stock exists");
    let tags = mapping.field("tags").expect("tags exists");

    assert_eq!(title.field_type, FieldType::Text);
    assert_eq!(stock.field_type, FieldType::Integer);
    assert_eq!(tags.field_type, FieldType::Text);
}

#[test]
fn index_mapping_infers_strings_as_text_with_keyword_subfield() {
    let document = serde_json::json!({
        "postcode": "33000",
        "city_code": "75103",
        "label": "1 Rue Payenne 75003 Paris"
    });

    let mapping = IndexMapping::infer_from_document(&document);
    let postcode = mapping.field("postcode").expect("postcode exists");
    let city_code = mapping.field("city_code").expect("city_code exists");
    let label = mapping.field("label").expect("label exists");

    // ES 8.6.1: `numeric_detection` is off by default
    // (`RootObjectMapper.java:64`), so a numeric string is mapped like any
    // other string, `text` + `keyword` sub-field with `ignore_above: 256`
    // (`DynamicFieldsBuilder.java:67-80`, `314-320`).
    for field in [postcode, city_code, label] {
        assert_eq!(field, &FieldMapping::dynamic_string());
        assert_eq!(field.field_type, FieldType::Text);
        let keyword = field.fields.get("keyword").expect("keyword sub-field");
        assert_eq!(keyword.field_type, FieldType::Keyword);
        assert_eq!(keyword.ignore_above, Some(256));
    }
}

#[test]
fn index_mapping_accepts_custom_analyzer_name() {
    // A1/A13: a non-builtin analyzer name (e.g. a user-defined
    // `autocomplete_analyzer`) is accepted and kept verbatim as
    // `custom_analyzer`; it resolves at index/query time against the index
    // `settings.analysis` block (not in scope at field-parse time). The
    // builtin `analyzer` slot stays `None`.
    let properties = serde_json::json!({
        "title": { "type": "text", "analyzer": "autocomplete_analyzer" }
    });

    let mapping = IndexMapping::from_properties_value(&properties).expect("custom analyzer parses");
    let title = mapping.field("title").expect("title exists");
    assert_eq!(title.analyzer, None);
    assert_eq!(
        title.custom_analyzer.as_deref(),
        Some("autocomplete_analyzer")
    );
}

#[test]
fn index_mapping_rejects_analyzer_on_non_text_field() {
    let properties = serde_json::json!({
        "year": { "type": "integer", "analyzer": "simple" }
    });

    let error = IndexMapping::from_properties_value(&properties).expect_err("analyzer on non-text");
    assert!(
        matches!(error, MappingError::AnalyzerNotSupported { .. }),
        "unexpected mapping error: {error:?}"
    );
}

#[test]
fn index_mapping_adds_default_mapping_for_new_fields() {
    let mut mapping = IndexMapping::default();
    mapping.set_field_mapping(
        "title",
        FieldMapping::new(FieldType::Text, Some(AnalyzerName::Standard)),
    );

    let document = serde_json::json!({
        "title": "one",
        "year": 2026
    });

    mapping.ensure_fields(&document);
    assert!(mapping.has_field("year"));
    assert_eq!(
        mapping.field("year").expect("year exists").field_type,
        FieldType::Integer
    );
}

/// ES 8.6.1 `KeywordFieldMapper.java:153-158` (`ignore_above`, default
/// `Integer.MAX_VALUE` at line 110, serialised only when set) and line 988
/// (`value.length() > ignoreAbove`, UTF-16 code units).
#[test]
fn keyword_ignore_above_parses_serialises_and_compares_utf16_length() {
    let properties = serde_json::json!({
        "code": { "type": "keyword", "ignore_above": 4 },
        "plain": { "type": "keyword" },
        "label": { "type": "text", "fields": { "raw": { "type": "keyword", "ignore_above": "3" } } }
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping should parse");

    let code = mapping.field("code").expect("code exists");
    assert_eq!(code.ignore_above, Some(4));
    assert_eq!(
        mapping.field("plain").expect("plain exists").ignore_above,
        None
    );
    let raw = mapping
        .resolve_field("label.raw")
        .expect("label.raw exists");
    assert_eq!(raw.ignore_above, Some(3));

    let rendered = mapping.as_value();
    assert_eq!(
        rendered["properties"]["code"],
        serde_json::json!({ "type": "keyword", "ignore_above": 4 })
    );
    assert_eq!(
        rendered["properties"]["plain"],
        serde_json::json!({ "type": "keyword" })
    );
    assert_eq!(
        rendered["properties"]["label"]["fields"]["raw"],
        serde_json::json!({ "type": "keyword", "ignore_above": 3 })
    );

    assert!(!code.ignores_value("abcd"));
    assert!(code.ignores_value("abcde"));
    // 4 chars, 8 UTF-8 bytes, 4 UTF-16 units: kept.
    assert!(!code.ignores_value("éééé"));
    // 2 chars, 4 UTF-16 units: kept; 3 chars, 6 units: dropped.
    assert!(!code.ignores_value("\u{1F600}\u{1F600}"));
    assert!(code.ignores_value("\u{1F600}\u{1F600}\u{1F600}"));
    assert!(mapping.ignores_value("label.raw", "\u{1F600}\u{1F600}"));
    assert!(!mapping.ignores_value("label", "a much longer text value"));
    assert!(mapping.index_terms("code", "abcde").is_empty());
    assert_eq!(mapping.index_terms("code", "abcd"), vec!["abcd"]);
}

#[test]
fn ignore_above_is_rejected_on_non_keyword_fields_and_non_integers() {
    let on_text = serde_json::json!({ "title": { "type": "text", "ignore_above": 10 } });
    let error = IndexMapping::from_properties_value(&on_text).expect_err("ignore_above on text");
    assert!(
        matches!(error, MappingError::IgnoreAboveNotSupported { .. }),
        "unexpected mapping error: {error:?}"
    );
    assert_eq!(
        error.to_string(),
        "unknown parameter [ignore_above] on mapper [title] of type [text]"
    );

    let not_integer = serde_json::json!({ "code": { "type": "keyword", "ignore_above": true } });
    let error = IndexMapping::from_properties_value(&not_integer).expect_err("boolean limit");
    assert!(
        matches!(error, MappingError::IgnoreAboveNotInteger { .. }),
        "unexpected mapping error: {error:?}"
    );
}

/// ES 8.6.1 `DynamicFieldsBuilder.java:314-320`: a dynamic string is `text`
/// with a `keyword` sub-field capped at 256; other JSON kinds get no
/// sub-field. `ensure_fields` never touches an already mapped field.
#[test]
fn dynamic_string_mapping_is_text_with_keyword_subfield() {
    let mut mapping = IndexMapping::from_properties_value(&serde_json::json!({
        "explicit": { "type": "text" }
    }))
    .expect("mapping should parse");
    mapping.ensure_fields(&serde_json::json!({
        "explicit": "kept as declared",
        "name": "Alpha",
        "tags": ["a", "b"],
        "count": 3
    }));

    assert!(mapping
        .field("explicit")
        .expect("explicit")
        .fields
        .is_empty());
    assert!(mapping.field("count").expect("count").fields.is_empty());
    let expected = serde_json::json!({
        "type": "text",
        "fields": { "keyword": { "type": "keyword", "ignore_above": 256 } }
    });
    let rendered = mapping.as_value();
    assert_eq!(rendered["properties"]["name"], expected);
    assert_eq!(rendered["properties"]["tags"], expected);
    assert_eq!(
        mapping
            .resolve_field("name.keyword")
            .expect("name.keyword")
            .field_type,
        FieldType::Keyword
    );
}
