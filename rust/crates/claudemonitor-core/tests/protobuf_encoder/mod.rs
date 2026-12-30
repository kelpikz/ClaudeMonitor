//! Test encoder for the protobuf blobs that `agy` saves in its conversation databases.
#![allow(dead_code)]

/// Encode one unsigned LEB128 number.
fn varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while value > 127 {
        out.push((value as u8 & 127) | 128);
        value >>= 7;
    }
    out.push(value as u8);
    out
}

/// Encode a number field.
pub fn number_field(field: u64, value: u64) -> Vec<u8> {
    [varint(field << 3), varint(value)].concat()
}

/// Encode a bytes field.
pub fn bytes_field(field: u64, value: &[u8]) -> Vec<u8> {
    [
        varint((field << 3) | 2),
        varint(value.len() as u64),
        value.to_vec(),
    ]
    .concat()
}

/// Encode a text field.
pub fn text_field(field: u64, value: &str) -> Vec<u8> {
    bytes_field(field, value.as_bytes())
}

/// Encode the token counts of one request. An empty `request_id` is left out.
pub fn usage_blob(
    model_id: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    request_id: &str,
) -> Vec<u8> {
    let mut out = [
        number_field(1, model_id),
        number_field(2, input),
        number_field(3, output),
        number_field(5, cache_read),
    ]
    .concat();
    if !request_id.is_empty() {
        out.extend(text_field(7, &format!("bot-{request_id}")));
        out.extend(text_field(11, request_id));
    }
    out
}

/// Values of one `gen_metadata` row. An empty `usage` is left out.
pub struct GenerationFixture<'a> {
    pub model_id: u64,
    pub model_name: &'a str,
    pub usage: Vec<u8>,
    pub retries: Vec<Vec<u8>>,
}

/// Encode one `gen_metadata.data` blob.
pub fn generation_blob(fixture: &GenerationFixture<'_>) -> Vec<u8> {
    let mut data = number_field(3, fixture.model_id);
    if !fixture.usage.is_empty() {
        data.extend(bytes_field(4, &fixture.usage));
    }
    for retry in &fixture.retries {
        data.extend(bytes_field(17, &bytes_field(2, retry)));
    }
    data.extend(text_field(19, fixture.model_name));
    bytes_field(1, &data)
}

/// Values of one `steps` row.
pub struct StepFixture {
    pub seconds: u64,
    pub usage: Vec<u8>,
}

/// Encode one `steps.metadata` blob.
pub fn step_blob(fixture: &StepFixture) -> Vec<u8> {
    [
        bytes_field(1, &number_field(1, fixture.seconds - 5)),
        bytes_field(8, &number_field(1, fixture.seconds)),
        bytes_field(9, &fixture.usage),
    ]
    .concat()
}

/// Encode one `trajectory_metadata_blob.data` blob.
pub fn trajectory_blob(seconds: u64, folder_uri: &str) -> Vec<u8> {
    [
        bytes_field(2, &number_field(1, seconds)),
        text_field(7, folder_uri),
    ]
    .concat()
}
