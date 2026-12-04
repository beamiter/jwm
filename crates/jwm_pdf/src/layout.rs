use crate::{PageText, PdfError, PdfRect, TextWord};
use roxmltree::{Document, Node, ParsingOptions};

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

pub(crate) fn extract(
    bytes: &[u8],
    first_page: u32,
    orientations: Vec<Orientation>,
) -> Result<Vec<PageText>, PdfError> {
    let text = std::str::from_utf8(bytes).map_err(|_| bad_layout())?;
    let xml = Document::parse_with_options(
        text,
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
