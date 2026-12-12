//! Small Arabic presentation-form shaper for egui's glyph-by-glyph text renderer.
//! egui handles bidirectional ordering; this maps base Arabic letters to their
//! Unicode contextual forms so joining works with the bundled Noto Naskh font.

fn forms(ch: char) -> Option<([u32; 4], bool, bool)> {
    let (isolated, final_form, initial, medial, joins_prev, joins_next) = match ch {
        '\u{0621}' => (0xfe80, 0, 0, 0, false, false),
        '\u{0622}' => (0xfe81, 0xfe82, 0, 0, true, false),
        '\u{0623}' => (0xfe83, 0xfe84, 0, 0, true, false),
        '\u{0624}' => (0xfe85, 0xfe86, 0, 0, true, false),
        '\u{0625}' => (0xfe87, 0xfe88, 0, 0, true, false),
        '\u{0626}' => (0xfe89, 0xfe8c, 0xfe8a, 0xfe8b, true, true),
        '\u{0627}' => (0xfe8d, 0xfe8e, 0, 0, true, false),
        '\u{0628}' => (0xfe8f, 0xfe90, 0xfe91, 0xfe92, true, true),
        '\u{0629}' => (0xfe93, 0xfe94, 0, 0, true, false),
        '\u{062a}' => (0xfe95, 0xfe98, 0xfe97, 0xfe96, true, true),
        '\u{062b}' => (0xfe99, 0xfe9c, 0xfe9b, 0xfe9a, true, true),
        '\u{062c}' => (0xfe9d, 0xfea0, 0xfe9f, 0xfe9e, true, true),
        '\u{062d}' => (0xfea1, 0xfea4, 0xfea3, 0xfea2, true, true),
        '\u{062e}' => (0xfea5, 0xfea8, 0xfea7, 0xfea6, true, true),
        '\u{062f}' => (0xfea9, 0xfeaa, 0, 0, true, false),
        '\u{0630}' => (0xfeab, 0xfeac, 0, 0, true, false),
        '\u{0631}' => (0xfead, 0xfeae, 0, 0, true, false),
        '\u{0632}' => (0xfeaf, 0xfeb0, 0, 0, true, false),
        '\u{0633}' => (0xfeb1, 0xfeb4, 0xfeb3, 0xfeb2, true, true),
        '\u{0634}' => (0xfeb5, 0xfeb8, 0xfeb7, 0xfeb6, true, true),
        '\u{0635}' => (0xfeb9, 0xfebc, 0xfebb, 0xfeba, true, true),
        '\u{0636}' => (0xfebd, 0xfec0, 0xfebf, 0xfebe, true, true),
        '\u{0637}' => (0xfec1, 0xfec4, 0xfec3, 0xfec2, true, true),
        '\u{0638}' => (0xfec5, 0xfec8, 0xfec7, 0xfec6, true, true),
        '\u{0639}' => (0xfec9, 0xfecc, 0xfecb, 0xfeca, true, true),
        '\u{063a}' => (0xfecd, 0xfed0, 0xfecf, 0xfece, true, true),
        '\u{0641}' => (0xfed1, 0xfed4, 0xfed3, 0xfed2, true, true),
        '\u{0642}' => (0xfed5, 0xfed8, 0xfed7, 0xfed6, true, true),
        '\u{0643}' => (0xfed9, 0xfedc, 0xfedb, 0xfeda, true, true),
        '\u{0644}' => (0xfedd, 0xfee0, 0xfedf, 0xfede, true, true),
        '\u{0645}' => (0xfee1, 0xfee4, 0xfee3, 0xfee2, true, true),
        '\u{0646}' => (0xfee5, 0xfee8, 0xfee7, 0xfee6, true, true),
        '\u{0647}' => (0xfee9, 0xfeec, 0xfeeb, 0xfeea, true, true),
        '\u{0648}' => (0xfeed, 0xfeee, 0, 0, true, false),
        '\u{0649}' => (0xfeef, 0xfef0, 0, 0, true, false),
        '\u{064a}' => (0xfef1, 0xfef4, 0xfef3, 0xfef2, true, true),
        '\u{0671}' => (0xfb50, 0xfb51, 0, 0, true, false),
        '\u{067e}' => (0xfb56, 0xfb59, 0xfb58, 0xfb57, true, true),
        '\u{0686}' => (0xfb7a, 0xfb7d, 0xfb7c, 0xfb7b, true, true),
        '\u{0698}' => (0xfb8a, 0xfb8b, 0, 0, true, false),
        '\u{06a9}' => (0xfb8e, 0xfb91, 0xfb90, 0xfb8f, true, true),
        '\u{06af}' => (0xfb92, 0xfb95, 0xfb94, 0xfb93, true, true),
        '\u{06cc}' => (0xfbfc, 0xfbff, 0xfbfe, 0xfbfd, true, true),
        _ => return None,
    };
    Some(([isolated, final_form, initial, medial], joins_prev, joins_next))
}

fn is_transparent_mark(ch: char) -> bool {
    matches!(ch as u32, 0x064b..=0x065f | 0x0670 | 0x06d6..=0x06ed)
}

pub fn shape_arabic(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut output = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\u{0644}' && index + 1 < chars.len() {
            let alef_ligature = match chars[index + 1] {
                '\u{0622}' => Some((0xfefb, 0xfefc)),
                '\u{0623}' => Some((0xfef7, 0xfef8)),
                '\u{0625}' => Some((0xfef9, 0xfefa)),
                '\u{0627}' => Some((0xfefb, 0xfefc)),
                _ => None,
            };
            if let Some((isolated, final_form)) = alef_ligature {
                let previous = chars[..index].iter().rev().copied().find(|c| !is_transparent_mark(*c));
                let connected_to_previous = previous.and_then(forms)
                    .is_some_and(|(_, _, next_connects)| next_connects);
                output.push(char::from_u32(if connected_to_previous { final_form } else { isolated }).unwrap_or(ch));
                index += 2;
                continue;
            }
        }
        let Some((glyph_forms, joins_prev, joins_next)) = forms(ch) else {
            output.push(ch);
            index += 1;
            continue;
        };
        let previous = chars[..index].iter().rev().copied().find(|c| !is_transparent_mark(*c));
        let next = chars[index + 1..].iter().copied().find(|c| !is_transparent_mark(*c));
        let connects_previous = previous.and_then(forms).is_some_and(|(_, _, next_connects)| next_connects) && joins_prev;
        let connects_next = next.and_then(forms).is_some_and(|(_, previous_connects, _)| previous_connects) && joins_next;
        let form_index = match (connects_previous, connects_next) {
            (true, true) => 3,
            (true, false) => 1,
            (false, true) => 2,
            (false, false) => 0,
        };
        output.push(char::from_u32(glyph_forms[form_index]).unwrap_or(ch));
        index += 1;
    }
    output
}

#[cfg(test)]
mod tests {
    use super::shape_arabic;
    #[test]
    fn joins_arabic_letters_contextually() {
        assert_eq!(shape_arabic("سلام"), "\u{feb3}\u{fefc}\u{fee1}");
    }
    #[test]
    fn preserves_latin_and_numbers() {
        assert_eq!(shape_arabic("File 123"), "File 123");
    }
}
