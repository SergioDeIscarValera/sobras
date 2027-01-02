//! The bodies that are not JSON: forms with files, and bytes that travel inside a text.

/// A field of a form.
#[derive(Debug, PartialEq)]
pub struct Field<'a> {
    pub name: String,
    pub value: &'a [u8],
}

/// The fields of a `multipart/form-data`, or None if it is not one.
pub fn read<'a>(kind: &str, body: &'a [u8]) -> Option<Vec<Field<'a>>> {
    let mut words = kind.split(';').map(str::trim);
    if !words.next()?.eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    let boundary = words.find_map(|word| value(word, "boundary"))?;
    let mark = format!("--{boundary}");
    let mut rest = body.strip_prefix(mark.as_bytes())?;
    let mark = format!("\r\n{mark}");
    let mut fields = Vec::new();
    while !rest.starts_with(b"--") {
        let after = rest.strip_prefix(b"\r\n")?;
        // With no heads at all, it would begin with the empty line.
        let head = find(after, b"\r\n\r\n")?;
        let (heads, inside) = (str::from_utf8(&after[..head]).ok()?, &after[head + 4..]);
        let about = heads.lines().find_map(|line| {
            let (name, about) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-disposition").then_some(about)
        })?;
        let name = about.split(';').find_map(|word| value(word.trim(), "name"))?;
        let end = find(inside, mark.as_bytes())?;
        fields.push(Field { name, value: &inside[..end] });
        rest = &inside[end + mark.len()..];
    }
    Some(fields)
}

/// What a word like `name="file"` says, if it is the one of this name.
fn value(word: &str, name: &str) -> Option<String> {
    let (its, value) = word.split_once('=')?;
    its.eq_ignore_ascii_case(name).then(|| value.trim_matches('"').into())
}

fn find(text: &[u8], what: &[u8]) -> Option<usize> {
    text.windows(what.len()).position(|window| window == what)
}

/// A form with these fields, and what to say that it is. The value of the last one is a
/// file, as a sound.
pub fn write(fields: &[Field]) -> (String, Vec<u8>) {
    let mut hasher = blake3::Hasher::new();
    for field in fields {
        hasher.update(field.value);
    }
    // Nothing of what is inside has the hash of all of it.
    let mark = hasher.finalize().to_hex();
    let mut body = Vec::new();
    for (place, Field { name, value }) in fields.iter().enumerate() {
        let file = if place + 1 == fields.len() { "; filename=\"part.wav\"" } else { "" };
        let about = format!("Content-Disposition: form-data; name=\"{name}\"{file}");
        body.extend(format!("--{mark}\r\n{about}\r\n\r\n").as_bytes());
        body.extend(*value);
        body.extend(b"\r\n");
    }
    body.extend(format!("--{mark}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={mark}"), body)
}

const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Bytes as a text in base64.
pub fn pack(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for three in bytes.chunks(3) {
        let all = three.iter().fold(0, |all, byte| all << 8 | u32::from(*byte));
        let all = all << (8 * (3 - three.len()));
        for place in 0..4 {
            let letter = LETTERS[(all >> (18 - 6 * place) & 63) as usize];
            text.push(if place > three.len() { '=' } else { letter.into() });
        }
    }
    text
}

/// The bytes of a text in base64, or None if it is not.
pub fn unpack(text: &str) -> Option<Vec<u8>> {
    let mut values = [None; 256];
    for (value, letter) in (0..).zip(LETTERS) {
        values[usize::from(*letter)] = Some(value);
    }
    let text = text.trim_end_matches('=').as_bytes();
    let mut bytes = Vec::with_capacity(text.len() / 4 * 3 + 2);
    for four in text.chunks(4) {
        let mut all = 0_u32;
        for letter in four {
            all = all << 6 | values[usize::from(*letter)]?;
        }
        let all = all << (6 * (4 - four.len()));
        // One letter alone is not even a byte.
        bytes.extend(&all.to_be_bytes()[1..1 + (four.len() * 6 / 8).max(1)]);
        if four.len() == 1 {
            return None;
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_come_back_from_a_text() {
        let known =
            [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg==")];
        for (bytes, text) in known {
            assert_eq!(pack(bytes.as_bytes()), text);
            assert_eq!(unpack(text).unwrap(), bytes.as_bytes());
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(unpack(&pack(&all)).unwrap(), all);
        assert!(unpack("Zg=a").is_none() && unpack("Z").is_none() && unpack("Z\n==").is_none());
    }

    #[test]
    fn a_form_gives_its_fields_as_they_are() {
        let kind = "multipart/form-data; boundary=\"XX\"";
        let body = b"--XX\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\none\r\n\
            --XX\r\ncontent-disposition: form-data; name=\"file\"; filename=\"a name.wav\"\r\n\
            Content-Type: audio/wav\r\n\r\n\x00\r\n--X\r\n\xff\r\n--XX--\r\n";
        let fields = read(kind, body).unwrap();
        assert_eq!(fields[0], Field { name: "model".into(), value: b"one" });
        assert_eq!(fields[1], Field { name: "file".into(), value: b"\x00\r\n--X\r\n\xff" });
        assert_eq!(fields.len(), 2);
        let (again, written) = write(&fields);
        assert_eq!(read(&again, &written).unwrap(), fields);
        assert!(read("application/json", body).is_none());
        assert!(read("multipart/form-data", body).is_none());
        for cut in 1..body.len() - 4 {
            assert!(read(kind, &body[..cut]).is_none(), "{cut}");
        }
    }
}
