use crate::{MAX_LAYOUT_BYTES, PageText, PdfError, PdfRect, TextWord};
use roxmltree::{Document, Node, ParsingOptions};
use std::borrow::Cow;

const MAX_WORDS: usize = 16_384;

pub(crate) struct Orientation {
    width: f64,
    height: f64,
    quarter_turn: bool,
}

pub(crate) fn orientation(info: &str, page: u32) -> Result<Orientation, PdfError> {
    let bad = || PdfError::InvalidWorkerOutput("pdfinfo");
    let field = |key| {
        info.lines().rev().find_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            if fields.next()? == "Page"
                && fields.next()?.parse::<u32>().ok()? == page
                && fields.next()? == key
            {
                Some(fields)
            } else {
                None
            }
        })
    };
    let mut size = field("size:").ok_or_else(bad)?;
    let width = size.next().and_then(valid_dimension).ok_or_else(bad)?;
    if size.next() != Some("x") {
        return Err(bad());
    }
    let height = size.next().and_then(valid_dimension).ok_or_else(bad)?;
    if size.next() != Some("pts") {
        return Err(bad());
    }
    let rotation = field("rot:")
        .and_then(|mut fields| fields.next())
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|value| value % 90 == 0)
        .ok_or_else(bad)?;
    Ok(Orientation {
        width,
        height,
        quarter_turn: rotation.rem_euclid(180) == 90,
    })
}

fn valid_dimension(value: &str) -> Option<f64> {
    value
        .parse()
        .ok()
        .filter(|value: &f64| value.is_finite() && *value > 0.0)
}

fn bad_layout() -> PdfError {
    PdfError::InvalidWorkerOutput("pdftotext")
}

fn xml_text(bytes: &[u8]) -> Result<Cow<'_, str>, PdfError> {
    let text = std::str::from_utf8(bytes).map_err(|_| bad_layout())?;
    // Poppler can emit a literal control character as an extracted glyph.
    // Replace characters outside the XML 1.0 Char production before parsing.
    let forbidden = |character: char| matches!(character, '\0'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}');
    let Some((first, _)) = text
        .char_indices()
        .find(|&(_, character)| forbidden(character))
    else {
        return Ok(Cow::Borrowed(text));
    };
    let extra: usize = text[first..]
        .chars()
        .filter(|&character| forbidden(character))
        .map(|character| char::REPLACEMENT_CHARACTER.len_utf8() - character.len_utf8())
        .sum();
    let length = text.len() + extra;
    if length > MAX_LAYOUT_BYTES {
        return Err(PdfError::OutputLimit);
    }
    let mut repaired = String::with_capacity(length);
    repaired.push_str(&text[..first]);
    repaired.extend(text[first..].chars().map(|character| {
        if forbidden(character) {
            char::REPLACEMENT_CHARACTER
        } else {
            character
        }
    }));
    Ok(Cow::Owned(repaired))
}

pub(crate) fn extract(
    bytes: &[u8],
    first_page: u32,
    orientations: Vec<Orientation>,
) -> Result<Vec<PageText>, PdfError> {
    let text = xml_text(bytes)?;
    let xml = Document::parse_with_options(
        &text,
        ParsingOptions {
            // Poppler emits its fixed XHTML doctype. External entities remain disabled.
            allow_dtd: true,
            nodes_limit: 128_000,
            entity_resolver: None,
        },
    )
    .map_err(|error| match error {
        roxmltree::Error::NodesLimitReached => PdfError::OutputLimit,
        _ => bad_layout(),
    })?;
    let mut pages = child(child(xml.root_element(), "body")?, "doc")?
        .children()
        .filter(|node| node.tag_name().name() == "page");
    let mut result = Vec::with_capacity(orientations.len());
    for (offset, orientation) in orientations.into_iter().enumerate() {
        let source = pages.next().ok_or_else(bad_layout)?;
        result.push(extract_page(
            source,
            first_page + offset as u32,
            orientation,
        )?);
    }
    if pages.next().is_some() {
        return Err(bad_layout());
    }
    Ok(result)
}

fn extract_page(
    source: Node<'_, '_>,
    page: u32,
    orientation: Orientation,
) -> Result<PageText, PdfError> {
    let width = source
        .attribute("width")
        .and_then(valid_dimension)
        .ok_or_else(bad_layout)?;
    let height = source
        .attribute("height")
        .and_then(valid_dimension)
        .ok_or_else(bad_layout)?;
    let (width, height) = display_size(width, height, orientation)?;
    let mut result = PageText {
        page,
        width_points: width,
        height_points: height,
        text: String::new(),
        words: Vec::new(),
    };
    for line in source
        .descendants()
        .filter(|node| node.tag_name().name() == "line")
    {
        let mut first_word = true;
        for word in line
            .children()
            .filter(|node| node.tag_name().name() == "word")
        {
            let text = word.text().unwrap_or_default().trim();
            let bounds = word_bounds(word, width, height)?;
            let Some(bounds) = bounds.filter(|_| !text.is_empty()) else {
                continue;
            };
            if result.words.len() == MAX_WORDS {
                return Err(PdfError::OutputLimit);
            }
            if !result.text.is_empty() {
                result.text.push(if first_word { '\n' } else { ' ' });
            }
            first_word = false;
            let start = result.text.len();
            result.text.push_str(text);
            result.words.push(TextWord {
                range: start..result.text.len(),
                bounds,
            });
        }
    }
    Ok(result)
}

fn child<'document, 'input>(
    node: Node<'document, 'input>,
    name: &str,
) -> Result<Node<'document, 'input>, PdfError> {
    node.children()
        .find(|child| child.tag_name().name() == name)
        .ok_or_else(bad_layout)
}

fn display_size(width: f64, height: f64, orientation: Orientation) -> Result<(f64, f64), PdfError> {
    // pdfinfo describes the physical crop box. Some Poppler versions emit
    // unrotated <page> sizes even though their word coordinates are rotated.
    let close = |a: f64, b: f64| (a - b).abs() <= 0.01_f64.max(b * 0.00001);
    if close(width, orientation.width) && close(height, orientation.height) {
        if orientation.quarter_turn {
            Ok((height, width))
        } else {
            Ok((width, height))
        }
    } else if orientation.quarter_turn
        && close(width, orientation.height)
        && close(height, orientation.width)
    {
        Ok((width, height))
    } else {
        Err(bad_layout())
    }
}

fn word_bounds(word: Node<'_, '_>, width: f64, height: f64) -> Result<Option<PdfRect>, PdfError> {
    let coordinate = |name, max| {
        word.attribute(name)
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .map(|value| value.clamp(0.0, max))
            .ok_or_else(bad_layout)
    };
    let bounds = PdfRect {
        x_min: coordinate("xMin", width)?,
        y_min: coordinate("yMin", height)?,
        x_max: coordinate("xMax", width)?,
        y_max: coordinate("yMax", height)?,
    };
    Ok((bounds.x_max > bounds.x_min && bounds.y_max > bounds.y_min).then_some(bounds))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract_word(word: &[u8]) -> Result<PageText, PdfError> {
        let output = [
            br#"<html><body><doc><page width="612" height="792"><line><word xMin="10" yMin="20" xMax="40" yMax="30">"#.as_slice(),
            word,
            b"</word></line></page></doc></body></html>",
        ].concat();
        let orientation = Orientation {
            width: 612.,
            height: 792.,
            quarter_turn: false,
        };
        Ok(extract(&output, 3, vec![orientation])?.remove(0))
    }

    #[test]
    fn poppler_literal_control_preserves_adjacent_text_geometry_and_xml_checks() {
        let page = extract_word(b"force\x02balance &amp; support").unwrap();
        assert_eq!(page.page, 3);
        assert_eq!(page.text, "force\u{fffd}balance & support");
        assert_eq!(page.words[0].range, 0..page.text.len());
        assert_eq!(
            page.words[0].bounds,
            PdfRect {
                x_min: 10.,
                y_min: 20.,
                x_max: 40.,
                y_max: 30.,
            }
        );
        for invalid in [
            b"force&#x2;balance".as_slice(),
            b"force&unresolved;",
            b"force\xff",
        ] {
            assert!(matches!(
                extract_word(invalid),
                Err(PdfError::InvalidWorkerOutput("pdftotext"))
            ));
        }
    }

    #[test]
    fn replacing_controls_respects_the_layout_byte_limit() {
        let output = vec![b'\x02'; MAX_LAYOUT_BYTES / 2];
        assert!(matches!(xml_text(&output), Err(PdfError::OutputLimit)));
    }
}
