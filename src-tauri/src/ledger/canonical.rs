use serde_json::{Number, Value};
use sha2::{Digest, Sha256};

pub(super) fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Value, out: &mut String) {
    match value {
        Value::Number(number) => out.push_str(&js_number(number)),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(object) => {
            let mut fields: Vec<_> = object.iter().collect();
            // UTF-8 lexicographic order preserves Unicode scalar order.
            fields.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
            out.push('{');
            for (index, (key, value)) in fields.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("a string is serializable"));
                out.push(':');
                write_json(value, out);
            }
            out.push('}');
        }
        _ => out.push_str(&value.to_string()),
    }
}

fn js_number(number: &Number) -> String {
    const MAX_SAFE: i64 = 9_007_199_254_740_991;
    if let Some(integer) = number
        .as_i64()
        .filter(|n| (-MAX_SAFE..=MAX_SAFE).contains(n))
    {
        return integer.to_string();
    }
    let number = number.as_f64().expect("JSON number is finite");
    if number == 0.0 {
        return "0".into();
    }
    let rendered = serde_json::to_string(&number.abs()).expect("a finite number is serializable");
    let (mantissa, exponent) = rendered
        .split_once('e')
        .map_or((rendered.as_str(), 0), |(m, e)| {
            (m, e.parse::<i32>().expect("JSON exponent is numeric"))
        });
    let decimal = mantissa.find('.').unwrap_or(mantissa.len()) as i32 + exponent;
    let raw_digits = mantissa.replace('.', "");
    let digits = raw_digits.trim_start_matches('0');
    let decimal = decimal - (raw_digits.len() - digits.len()) as i32;
    let digits = digits.trim_end_matches('0');
    let mut out = if number < 0.0 {
        String::from("-")
    } else {
        String::new()
    };
    if decimal > 21 || decimal <= -6 {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push_str(&format!("e{:+}", decimal - 1));
    } else if decimal <= 0 {
        out.push_str("0.");
        out.push_str(&"0".repeat(-decimal as usize));
        out.push_str(digits);
    } else {
        let decimal = decimal as usize;
        if decimal >= digits.len() {
            out.push_str(digits);
            out.push_str(&"0".repeat(decimal - digits.len()));
        } else {
            out.push_str(&digits[..decimal]);
            out.push('.');
            out.push_str(&digits[decimal..]);
        }
    }
    out
}

pub(super) fn hash_payload(value: &Value) -> String {
    format!("{:x}", Sha256::digest(canonical_json(value)))
}

pub(super) fn short_hash(value: &Value, len: usize) -> String {
    let mut digest = hash_payload(value);
    digest.truncate(len);
    digest
}

#[test]
fn javascript_number_and_unicode_key_canonicalization() {
    let input: Value =
        serde_json::from_str(r#"{"𐀀":1e21,"":1e20,"negative":-0.0,"小":[1e-6,1e-7,199.0,null]}"#)
            .unwrap();
    assert_eq!(
        canonical_json(&input),
        r#"{"negative":0,"小":[0.000001,1e-7,199,null],"":100000000000000000000,"𐀀":1e+21}"#
    );
}
