//! Small reader for protobuf messages that have no published schema.

/// The bytes are not a valid protobuf message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidProtobuf;

/// One field value. Fixed 32-bit and 64-bit fields are skipped.
#[derive(Debug, Clone, Copy)]
enum FieldValue<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

/// The decoded fields of one message, in file order.
#[derive(Debug, Clone, Default)]
pub struct Message<'a> {
    fields: Vec<(u64, FieldValue<'a>)>,
}

impl<'a> Message<'a> {
    /// Decode the top level of `data`. Nested messages stay bytes until [`Message::nested`].
    pub fn parse(mut data: &'a [u8]) -> Result<Self, InvalidProtobuf> {
        let mut fields = Vec::new();
        while !data.is_empty() {
            let tag = take_varint(&mut data)?;
            let field = tag >> 3;
            if field == 0 {
                return Err(InvalidProtobuf);
            }
            match tag & 7 {
                0 => fields.push((field, FieldValue::Number(take_varint(&mut data)?))),
                1 => {
                    take_bytes(&mut data, 8)?;
                }
                2 => {
                    let length = take_varint(&mut data)?;
                    let value = take_bytes(&mut data, length)?;
                    fields.push((field, FieldValue::Bytes(value)));
                }
                5 => {
                    take_bytes(&mut data, 4)?;
                }
                _ => return Err(InvalidProtobuf),
            }
        }
        Ok(Self { fields })
    }

    /// Return a number field, or 0 (the protobuf default) if it is missing.
    pub fn number(&self, field: u64) -> u64 {
        self.values(field)
            .filter_map(|value| match value {
                FieldValue::Number(number) => Some(number),
                FieldValue::Bytes(_) => None,
            })
            .last()
            .unwrap_or(0)
    }

    /// Return every value of a bytes field.
    pub fn repeated(&self, field: u64) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.values(field).filter_map(|value| match value {
            FieldValue::Bytes(bytes) => Some(bytes),
            FieldValue::Number(_) => None,
        })
    }

    /// Return a bytes field, if it is present.
    pub fn bytes(&self, field: u64) -> Option<&'a [u8]> {
        self.repeated(field).last()
    }

    /// Return a trimmed text field, or an empty text if it is missing.
    pub fn text(&self, field: u64) -> String {
        String::from_utf8_lossy(self.bytes(field).unwrap_or_default())
            .trim()
            .to_string()
    }

    /// Decode a nested message, or an empty message if the field is missing.
    pub fn nested(&self, field: u64) -> Result<Message<'a>, InvalidProtobuf> {
        Message::parse(self.bytes(field).unwrap_or_default())
    }

    fn values(&self, field: u64) -> impl Iterator<Item = FieldValue<'a>> + '_ {
        self.fields
            .iter()
            .filter(move |(number, _)| *number == field)
            .map(|(_, value)| *value)
    }
}

/// Remove one LEB128 number (at most 10 bytes) from the start of `data`.
fn take_varint(data: &mut &[u8]) -> Result<u64, InvalidProtobuf> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let (&byte, rest) = data.split_first().ok_or(InvalidProtobuf)?;
        *data = rest;
        let part = u64::from(byte & 127);
        if shift == 63 && part > 1 {
            return Err(InvalidProtobuf);
        }
        value |= part << shift;
        if byte < 128 {
            return Ok(value);
        }
    }
    Err(InvalidProtobuf)
}

/// Remove `length` bytes from the start of `data`.
fn take_bytes<'a>(data: &mut &'a [u8], length: u64) -> Result<&'a [u8], InvalidProtobuf> {
    let length = usize::try_from(length).map_err(|_| InvalidProtobuf)?;
    let (value, rest) = data.split_at_checked(length).ok_or(InvalidProtobuf)?;
    *data = rest;
    Ok(value)
}
