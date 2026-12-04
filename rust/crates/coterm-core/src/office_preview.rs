//! Read-only, bounded Office document previews.
//!
//! The parser produces the same two-stage models consumed by the existing
//! React spreadsheet and presentation viewers. Nothing in this module executes
//! formulas, follows external relationships, or runs embedded document code.

use std::{
    collections::HashMap,
    io::{Cursor, Read},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use calamine::{Data, Reader, Xlsx};
use chrono::{DateTime, Datelike, NaiveDate};
use quick_xml::{Reader as XmlReader, events::Event};
use serde::Serialize;
use serde_json::Value;
use ssf_rs::Value as SsfValue;
use zip::ZipArchive;

const MAX_SPREADSHEET_BYTES: usize = 25_000_000;
pub(crate) const MAX_PRESENTATION_BYTES: usize = 50_000_000;
const MAX_SHEETS: usize = 32;
const MAX_ROWS: usize = 200;
const MAX_COLUMNS: usize = 50;
const MAX_SLIDES: usize = 100;
const MAX_ELEMENTS_PER_SLIDE: usize = 500;
const MAX_IMAGE_BYTES: usize = 8_000_000;
const MAX_XML_BYTES: u64 = 16_000_000;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpreadsheetModel {
    pub format: &'static str,
    pub limited: bool,
    pub sheets: Vec<SpreadsheetSheet>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpreadsheetSheet {
    pub name: String,
    pub index: usize,
    pub row_count: usize,
    pub column_count: usize,
    pub truncated: bool,
    pub cells: Vec<SpreadsheetCell>,
    pub merged_ranges: Vec<MergedRange>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpreadsheetCell {
    pub row: usize,
    pub column: usize,
    pub value: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MergedRange {
    pub start_row: usize,
    pub start_column: usize,
    pub end_row: usize,
    pub end_column: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PresentationModel {
    pub width: usize,
    pub height: usize,
    pub slides: Vec<PresentationSlide>,
    pub limited: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PresentationSlide {
    pub index: usize,
    pub elements: Vec<PresentationElement>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PresentationElement {
    pub kind: &'static str,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_data_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fill_color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl PresentationElement {
    fn positioned(kind: &'static str, position: Position) -> Self {
        Self {
            kind,
            x: position.x,
            y: position.y,
            width: position.width,
            height: position.height,
            text: None,
            image_data_url: None,
            fill_color: None,
            label: None,
        }
    }
}

#[derive(Clone, Copy)]
struct Position {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

pub(crate) fn parse_spreadsheet(bytes: &[u8], extension: &str) -> Result<SpreadsheetModel, String> {
    if bytes.len() > MAX_SPREADSHEET_BYTES {
        return Err("Spreadsheet exceeds the 25 MB preview limit.".to_owned());
    }
    match extension {
        ".csv" => parse_delimited(bytes, b',', "csv"),
        ".tsv" => parse_delimited(bytes, b'\t', "tsv"),
        ".xlsx" => parse_xlsx(bytes),
        _ => Err("Unsupported spreadsheet preview format.".to_owned()),
    }
}

fn parse_xlsx(bytes: &[u8]) -> Result<SpreadsheetModel, String> {
    let mut workbook: Xlsx<_> = Xlsx::new(Cursor::new(bytes))
        .map_err(|error| format!("Malformed XLSX workbook: {error:?}"))?;
    let names = workbook.sheet_names();
    if names.len() > MAX_SHEETS {
        return Err(format!("Workbook has more than {MAX_SHEETS} sheets."));
    }
    let mut sheets = Vec::with_capacity(names.len());
    for (index, name) in names.iter().enumerate() {
        let range = workbook
            .worksheet_range(name)
            .map_err(|_| format!("Workbook sheet is unavailable: {name}."))?;
        let formulas = workbook
            .worksheet_formula(name)
            .map_err(|_| format!("Workbook sheet is unavailable: {name}."))?;
        let styles = workbook
            .worksheet_style(name)
            .map_err(|_| format!("Workbook sheet is unavailable: {name}."))?;
        let (start_row, start_column) = range.start().unwrap_or((0, 0));
        let source_rows = range.height().max(1);
        let source_columns = range.width().max(1);
        let row_count = source_rows.min(MAX_ROWS);
        let column_count = source_columns.min(MAX_COLUMNS);
        let mut cells = Vec::new();
        for row in 0..row_count {
            for column in 0..column_count {
                let value = range
                    .get((row, column))
                    .map(|cell| {
                        let format_code = styles
                            .get((start_row + row as u32, start_column + column as u32))
                            .and_then(|style| style.number_format.as_ref())
                            .map(|format| format.format_code.as_str())
                            .unwrap_or("General");
                        cell_value(cell, format_code, workbook.has_1904_epoch())
                    })
                    .unwrap_or(Value::Null);
                let formula = formulas
                    .start()
                    .and_then(|(formula_row, formula_column)| {
                        (start_row as usize + row)
                            .checked_sub(formula_row as usize)
                            .zip(
                                (start_column as usize + column)
                                    .checked_sub(formula_column as usize),
                            )
                    })
                    .and_then(|position| formulas.get(position))
                    .filter(|formula| !formula.is_empty())
                    .cloned();
                if value.is_null() && formula.is_none() {
                    continue;
                }
                cells.push(SpreadsheetCell {
                    row,
                    column,
                    value,
                    formula,
                });
            }
        }
        let merged_ranges = workbook
            .merge_cells_by_sheet_name(name)
            .map_err(|_| format!("Workbook sheet is unavailable: {name}."))?
            .into_iter()
            .take(200)
            .map(|merge| MergedRange {
                start_row: (merge.start.0.saturating_sub(start_row)) as usize,
                start_column: (merge.start.1.saturating_sub(start_column)) as usize,
                end_row: (merge.end.0.saturating_sub(start_row) as usize).min(row_count - 1),
                end_column: (merge.end.1.saturating_sub(start_column) as usize)
                    .min(column_count - 1),
            })
            .collect();
        sheets.push(SpreadsheetSheet {
            name: name.clone(),
            index,
            row_count,
            column_count,
            truncated: source_rows > MAX_ROWS || source_columns > MAX_COLUMNS,
            cells,
            merged_ranges,
        });
    }
    let limited = sheets.iter().any(|sheet| sheet.truncated);
    Ok(SpreadsheetModel {
        format: "xlsx",
        limited,
        sheets,
    })
}

fn parse_delimited(
    bytes: &[u8],
    delimiter: u8,
    format: &'static str,
) -> Result<SpreadsheetModel, String> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .delimiter(delimiter)
        .flexible(true)
        .from_reader(bytes);
    let mut source_rows = 0_usize;
    let mut source_columns = 0_usize;
    let mut cells = Vec::new();
    for (row, record) in reader.records().enumerate() {
        let record = record.map_err(|_| format!("Malformed {} preview.", format.to_uppercase()))?;
        source_rows += 1;
        source_columns = source_columns.max(record.len());
        if row >= MAX_ROWS {
            continue;
        }
        for (column, text) in record.iter().take(MAX_COLUMNS).enumerate() {
            cells.push(SpreadsheetCell {
                row,
                column,
                value: delimited_value(text),
                formula: None,
            });
        }
    }
    let row_count = source_rows.clamp(1, MAX_ROWS);
    let column_count = source_columns.clamp(1, MAX_COLUMNS);
    let truncated = source_rows > MAX_ROWS || source_columns > MAX_COLUMNS;
    Ok(SpreadsheetModel {
        format,
        limited: truncated,
        sheets: vec![SpreadsheetSheet {
            name: "Sheet1".to_owned(),
            index: 0,
            row_count,
            column_count,
            truncated,
            cells,
            merged_ranges: Vec::new(),
        }],
    })
}

fn delimited_value(text: &str) -> Value {
    match text {
        // SheetJS preserves delimited numeric text exactly (including leading
        // zeroes and decimal precision); only uppercase booleans are native.
        "TRUE" => Value::Bool(true),
        "FALSE" => Value::Bool(false),
        _ => Value::String(text.to_owned()),
    }
}

fn cell_value(cell: &Data, format_code: &str, date1904: bool) -> Value {
    match cell {
        Data::Empty => Value::Null,
        Data::String(value) | Data::DurationIso(value) => Value::String(
            ssf_rs::format(format_code, &SsfValue::Text(value.clone()), date1904)
                .unwrap_or_else(|_| value.clone()),
        ),
        Data::Int(value) => formatted_number(*value as f64, format_code, date1904),
        Data::Float(value) => formatted_number(*value, format_code, date1904),
        Data::Bool(value) => Value::String(if *value { "TRUE" } else { "FALSE" }.to_owned()),
        Data::DateTime(value) => Value::String(
            ssf_rs::format(format_code, &SsfValue::Num(value.as_f64()), date1904).unwrap_or_else(
                |_| {
                    value
                        .as_datetime()
                        .map(|date| default_date_display(date.date()))
                        .unwrap_or_else(|| value.to_string())
                },
            ),
        ),
        Data::DateTimeIso(value) => Value::String(
            DateTime::parse_from_rfc3339(value)
                .map(|date| default_date_display(date.date_naive()))
                .or_else(|_| NaiveDate::parse_from_str(value, "%Y-%m-%d").map(default_date_display))
                .unwrap_or_else(|_| value.clone()),
        ),
        Data::Error(value) => Value::String(value.to_string()),
    }
}

fn formatted_number(value: f64, format_code: &str, date1904: bool) -> Value {
    Value::String(
        ssf_rs::format(format_code, &SsfValue::Num(value), date1904)
            .or_else(|_| ssf_rs::format("General", &SsfValue::Num(value), date1904))
            .unwrap_or_else(|_| value.to_string()),
    )
}

// SheetJS uses the short US date as the default `w` display for ISO date cells.
// Numeric cells use the bundled SheetJS-compatible SSF formatter above.
fn default_date_display(date: NaiveDate) -> String {
    format!("{}/{}/{}", date.month(), date.day(), date.year() % 100)
}

pub(crate) fn parse_presentation(bytes: &[u8]) -> Result<PresentationModel, String> {
    if bytes.len() > MAX_PRESENTATION_BYTES {
        return Err("Presentation exceeds the 50 MB preview limit.".to_owned());
    }
    let mut archive =
        ZipArchive::new(Cursor::new(bytes)).map_err(|_| "Malformed PPTX archive.".to_owned())?;
    let presentation_path = "ppt/presentation.xml";
    let presentation = parse_zip_xml(&mut archive, presentation_path)?;
    let slide_size = presentation.child("p:sldSz");
    let width = emu(slide_size.and_then(|node| node.attribute("cx")), 10_000);
    let height = emu(slide_size.and_then(|node| node.attribute("cy")), 5_625);
    let relationships = zip_relationships(&mut archive, "ppt/_rels/presentation.xml.rels")?;
    let slide_ids = presentation
        .child("p:sldIdLst")
        .map(|list| list.children_named("p:sldId").collect::<Vec<_>>())
        .unwrap_or_default();
    let mut slides = Vec::new();
    for (index, slide_id) in slide_ids.into_iter().take(MAX_SLIDES).enumerate() {
        let Some(target) = slide_id
            .attribute("r:id")
            .and_then(|id| relationships.get(id))
            .cloned()
        else {
            continue;
        };
        let slide_path = resolve_zip_path(presentation_path, &target);
        slides.push(parse_slide(
            &mut archive,
            &slide_path,
            index,
            width,
            height,
        )?);
    }
    if slides.is_empty() {
        return Err("PPTX contains no readable slides.".to_owned());
    }
    let limited = slides.len() >= MAX_SLIDES;
    Ok(PresentationModel {
        width,
        height,
        slides,
        limited,
    })
}

fn parse_slide(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    slide_path: &str,
    index: usize,
    slide_width: usize,
    slide_height: usize,
) -> Result<PresentationSlide, String> {
    let document = parse_zip_xml(archive, slide_path)?;
    let relationships_path = slide_relationships_path(slide_path);
    let relationships = zip_relationships(archive, &relationships_path)?;
    let Some(tree) = document
        .child("p:cSld")
        .and_then(|root| root.child("p:spTree"))
    else {
        return Ok(PresentationSlide {
            index,
            elements: Vec::new(),
        });
    };
    let mut shapes = Vec::new();
    for name in ["p:sp", "p:pic", "p:graphicFrame"] {
        shapes.extend(tree.children_named(name));
    }
    let mut elements = shapes
        .iter()
        .take(MAX_ELEMENTS_PER_SLIDE)
        .map(|shape| {
            parse_slide_element(
                shape,
                slide_path,
                &relationships,
                archive,
                slide_width,
                slide_height,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    if shapes.len() > MAX_ELEMENTS_PER_SLIDE {
        elements.push(PresentationElement {
            kind: "unsupported",
            x: 0,
            y: 0,
            width: slide_width,
            height: 22,
            text: None,
            image_data_url: None,
            fill_color: None,
            label: Some("Additional slide elements were omitted.".to_owned()),
        });
    }
    Ok(PresentationSlide { index, elements })
}

fn parse_slide_element(
    shape: &XmlNode,
    slide_path: &str,
    relationships: &HashMap<String, String>,
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    slide_width: usize,
    slide_height: usize,
) -> Result<PresentationElement, String> {
    let transform = shape
        .child("p:spPr")
        .or_else(|| shape.child("p:xfrm"))
        .and_then(|properties| properties.child("a:xfrm"));
    let offset = transform.and_then(|node| node.child("a:off"));
    let extent = transform.and_then(|node| node.child("a:ext"));
    let position = Position {
        x: emu(offset.and_then(|node| node.attribute("x")), 0).min(slide_width),
        y: emu(offset.and_then(|node| node.attribute("y")), 0).min(slide_height),
        width: emu(extent.and_then(|node| node.attribute("cx")), 120)
            .min(slide_width)
            .max(1),
        height: emu(extent.and_then(|node| node.attribute("cy")), 60)
            .min(slide_height)
            .max(1),
    };
    if let Some(image_id) = shape
        .child("p:blipFill")
        .and_then(|fill| fill.child("a:blip"))
        .and_then(|blip| blip.attribute("r:embed"))
    {
        let image = match relationships
            .get(image_id)
            .map(|target| resolve_zip_path(slide_path, target))
        {
            Some(path) => read_optional_zip_bytes(archive, &path, MAX_IMAGE_BYTES as u64 + 1)?
                .map(|image| (path, image)),
            None => None,
        };
        if let Some((path, image)) = image
            && image.len() <= MAX_IMAGE_BYTES
        {
            let mut element = PresentationElement::positioned("image", position);
            element.image_data_url = Some(format!(
                "data:{};base64,{}",
                mime_for_image(&path),
                BASE64_STANDARD.encode(image)
            ));
            return Ok(element);
        }
        let mut element = PresentationElement::positioned("unsupported", position);
        element.label = Some("Image is too large or unavailable.".to_owned());
        return Ok(element);
    }
    let text = text_from_shape(shape);
    if !text.is_empty() {
        let mut element = PresentationElement::positioned("text", position);
        element.text = Some(text);
        element.fill_color = shape_color(shape);
        return Ok(element);
    }
    if shape.child("p:spPr").is_some() || shape.child("p:graphicFrame").is_some() {
        let mut element = PresentationElement::positioned("shape", position);
        element.fill_color = shape_color(shape);
        return Ok(element);
    }
    let mut element = PresentationElement::positioned("unsupported", position);
    element.label = Some("Unsupported PowerPoint element.".to_owned());
    Ok(element)
}

#[derive(Debug)]
struct XmlNode {
    name: String,
    attributes: HashMap<String, String>,
    children: Vec<XmlNode>,
    text: String,
}

impl XmlNode {
    fn child(&self, name: &str) -> Option<&XmlNode> {
        self.children.iter().find(|child| child.name == name)
    }

    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XmlNode> {
        self.children.iter().filter(move |child| child.name == name)
    }

    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes.get(name).map(String::as_str)
    }
}

fn parse_zip_xml(archive: &mut ZipArchive<Cursor<&[u8]>>, path: &str) -> Result<XmlNode, String> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let bytes = read_optional_zip_bytes(archive, path, MAX_XML_BYTES)?
        .ok_or_else(|| format!("PPTX is missing {name}."))?;
    parse_xml(&bytes, name)
}

fn parse_xml(bytes: &[u8], name: &str) -> Result<XmlNode, String> {
    let mut reader = XmlReader::from_reader(bytes);
    reader.config_mut().trim_text(false);
    let mut stack = Vec::<XmlNode>::new();
    let mut root = None;
    let mut buffer = Vec::new();
    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(event)) => stack.push(xml_node(&event, name)?),
            Ok(Event::Empty(event)) => {
                let node = xml_node(&event, name)?;
                append_xml_node(node, &mut stack, &mut root, name)?;
            }
            Ok(Event::Text(event)) => {
                if let Some(node) = stack.last_mut() {
                    let text = event.xml10_content();
                    let text = quick_xml::escape::unescape(&text)
                        .map_err(|_| format!("Malformed PPTX XML: {name}."))?;
                    node.text.push_str(&text);
                }
            }
            Ok(Event::CData(event)) => {
                if let Some(node) = stack.last_mut() {
                    let text = event.xml10_content();
                    node.text.push_str(&text);
                }
            }
            Ok(Event::End(_)) => {
                let node = stack
                    .pop()
                    .ok_or_else(|| format!("Malformed PPTX XML: {name}."))?;
                append_xml_node(node, &mut stack, &mut root, name)?;
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(_) => return Err(format!("Malformed PPTX XML: {name}.")),
        }
        buffer.clear();
    }
    if !stack.is_empty() {
        return Err(format!("Malformed PPTX XML: {name}."));
    }
    root.ok_or_else(|| format!("Malformed PPTX XML: {name}."))
}

fn xml_node(event: &quick_xml::events::BytesStart<'_>, name: &str) -> Result<XmlNode, String> {
    let mut attributes = HashMap::new();
    for attribute in event.attributes().with_checks(false) {
        let attribute = attribute.map_err(|_| format!("Malformed PPTX XML: {name}."))?;
        let key = attribute.key.as_ref().to_owned();
        let value = attribute
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|_| format!("Malformed PPTX XML: {name}."))?;
        attributes.insert(key, value.into_owned());
    }
    Ok(XmlNode {
        name: event.name().as_ref().to_owned(),
        attributes,
        children: Vec::new(),
        text: String::new(),
    })
}

fn append_xml_node(
    node: XmlNode,
    stack: &mut [XmlNode],
    root: &mut Option<XmlNode>,
    name: &str,
) -> Result<(), String> {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(node);
    } else if root.replace(node).is_some() {
        return Err(format!("Malformed PPTX XML: {name}."));
    }
    Ok(())
}

fn zip_relationships(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    path: &str,
) -> Result<HashMap<String, String>, String> {
    let Some(bytes) = read_optional_zip_bytes(archive, path, MAX_XML_BYTES)? else {
        return Ok(HashMap::new());
    };
    let document = parse_xml(&bytes, "relationships")?;
    Ok(document
        .children_named("Relationship")
        .filter_map(|relationship| {
            Some((
                relationship.attribute("Id")?.to_owned(),
                relationship.attribute("Target")?.to_owned(),
            ))
        })
        .collect())
}

fn read_optional_zip_bytes(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    path: &str,
    limit: u64,
) -> Result<Option<Vec<u8>>, String> {
    let Ok(file) = archive.by_name(path) else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|_| "Malformed PPTX archive.".to_owned())?;
    Ok(Some(bytes))
}

fn text_from_shape(shape: &XmlNode) -> String {
    shape
        .child("p:txBody")
        .map(|body| {
            body.children_named("a:p")
                .map(collect_text)
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn collect_text(node: &XmlNode) -> String {
    if let Some(text) = node.child("a:t") {
        return text.text.clone();
    }
    ["a:r", "a:fld", "a:endParaRPr"]
        .into_iter()
        .flat_map(|name| node.children_named(name))
        .map(collect_text)
        .collect()
}

fn shape_color(shape: &XmlNode) -> Option<String> {
    shape
        .child("p:spPr")?
        .child("a:solidFill")?
        .child("a:srgbClr")?
        .attribute("val")
        .map(|color| format!("#{color}"))
}

fn resolve_zip_path(source: &str, target: &str) -> String {
    let base = source
        .rsplit_once('/')
        .map(|(base, _)| format!("{base}/"))
        .unwrap_or_default();
    let mut resolved = Vec::<&str>::new();
    let joined = format!("{base}{target}");
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                resolved.pop();
            }
            part => resolved.push(part),
        }
    }
    resolved.join("/")
}

fn slide_relationships_path(slide_path: &str) -> String {
    let (directory, file) = slide_path.rsplit_once('/').unwrap_or(("", slide_path));
    format!("{directory}/_rels/{file}.rels")
}

fn mime_for_image(path: &str) -> &'static str {
    let lower = path.to_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else {
        "application/octet-stream"
    }
}

fn emu(value: Option<&str>, fallback: usize) -> usize {
    value
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| (value / 9525.0).round() as usize)
        .unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use zip::{ZipWriter, write::SimpleFileOptions};

    use super::{parse_presentation, parse_spreadsheet};

    fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut output = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut output);
            for (path, contents) in entries {
                zip.start_file(*path, SimpleFileOptions::default()).unwrap();
                zip.write_all(contents).unwrap();
            }
            zip.finish().unwrap();
        }
        output.into_inner()
    }

    use std::io::Cursor;

    #[test]
    fn office_preview_csv_tsv_and_caps_match_the_grid_contract() {
        let csv = parse_spreadsheet("姓名,值,TRUE\nmaintainer,42,false\n".as_bytes(), ".csv")
            .expect("CSV");
        assert_eq!(csv.format, "csv");
        assert_eq!(csv.sheets[0].row_count, 2);
        assert_eq!(csv.sheets[0].cells[4].value, "42");
        assert_eq!(csv.sheets[0].cells[2].value, true);
        assert_eq!(csv.sheets[0].cells[5].value, "false");
        let preserved = parse_spreadsheet("001,1.50,1e3,+1,1.\n".as_bytes(), ".csv")
            .expect("lossless delimited numeric text");
        let values = preserved.sheets[0]
            .cells
            .iter()
            .map(|cell| cell.value.as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(values, ["001", "1.50", "1e3", "+1", "1."]);
        let tsv = parse_spreadsheet("a\tb\n1\t2\n".as_bytes(), ".tsv").expect("TSV");
        assert_eq!(tsv.format, "tsv");
        assert_eq!(tsv.sheets[0].column_count, 2);
        assert!(parse_spreadsheet(&vec![0; 25_000_001], ".xlsx").is_err());
    }

    #[test]
    fn office_preview_xlsx_keeps_sheets_formulas_and_merged_ranges() {
        let bytes = archive(&[
            ("[Content_Types].xml", br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/></Types>"#),
            ("_rels/.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId0" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#),
            ("xl/workbook.xml", r#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="中文資料" sheetId="1" r:id="rId1"/><sheet name="第二頁" sheetId="2" r:id="rId2"/></sheets></workbook>"#.as_bytes()),
            ("xl/_rels/workbook.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#),
            ("xl/worksheets/sheet1.xml", r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><dimension ref="A1:B3"/><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>姓名</t></is></c><c r="B1" t="inlineStr"><is><t>值</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>maintainer</t></is></c><c r="B2"><v>42</v></c></row><row r="3"><c r="A3" t="inlineStr"><is><t>合計</t></is></c><c r="B3"><f>B2*2</f><v>84</v></c></row></sheetData><mergeCells count="1"><mergeCell ref="A1:B1"/></mergeCells></worksheet>"#.as_bytes()),
            ("xl/worksheets/sheet2.xml", r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><dimension ref="A1:A2"/><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>第二頁</t></is></c></row><row r="2"><c r="A2" t="d"><v>2026-01-02T00:00:00Z</v></c></row></sheetData></worksheet>"#.as_bytes()),
        ]);
        let model = parse_spreadsheet(&bytes, ".xlsx").expect("XLSX");
        let names = model
            .sheets
            .iter()
            .map(|sheet| sheet.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["中文資料", "第二頁"]);
        let first = &model.sheets[0];
        assert_eq!((first.row_count, first.column_count), (3, 2));
        assert_eq!(first.cells[2].value, "maintainer");
        assert_eq!(first.cells[5].formula.as_deref(), Some("B2*2"));
        assert_eq!(first.cells[5].value, "84");
        assert_eq!(first.merged_ranges.len(), 1);
        assert_eq!(first.merged_ranges[0].end_column, 1);
        assert_eq!(model.sheets[1].cells[1].value, "1/2/26");
    }

    #[test]
    fn office_preview_xlsx_applies_sheetjs_custom_number_and_date_formats() {
        let workbook = r#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="格式" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
        let styles = r##"<?xml version="1.0"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><numFmts count="7"><numFmt numFmtId="164" formatCode="#,##0.00"/><numFmt numFmtId="165" formatCode="yyyy-mm-dd hh:mm:ss"/><numFmt numFmtId="166" formatCode="[$-409]dddd, mmmm d, yyyy"/><numFmt numFmtId="167" formatCode="[h]:mm:ss"/><numFmt numFmtId="168" formatCode="# ??/??"/><numFmt numFmtId="169" formatCode="[&gt;=100]0.0,&quot;K&quot;;0.0"/><numFmt numFmtId="170" formatCode="$#,##0.00"/></numFmts><fonts count="1"><font/></fonts><fills count="1"><fill/></fills><borders count="1"><border/></borders><cellStyleXfs count="1"><xf/></cellStyleXfs><cellXfs count="9"><xf numFmtId="0"/><xf numFmtId="2"/><xf numFmtId="164"/><xf numFmtId="165"/><xf numFmtId="166"/><xf numFmtId="167"/><xf numFmtId="168"/><xf numFmtId="169"/><xf numFmtId="170"/></cellXfs></styleSheet>"##;
        let sheet = r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><dimension ref="A1:A9"/><sheetData><row r="1"><c r="A1" s="1"><v>2.675</v></c></row><row r="2"><c r="A2" s="2"><v>2.675</v></c></row><row r="3"><c r="A3" s="3"><v>46023.5416667</v></c></row><row r="4"><c r="A4" s="4"><v>46023</v></c></row><row r="5"><c r="A5" s="5"><v>1.5</v></c></row><row r="6"><c r="A6" s="6"><v>1.625</v></c></row><row r="7"><c r="A7" s="7"><v>125000</v></c></row><row r="8"><c r="A8" s="8"><v>1234.5</v></c></row><row r="9"><c r="A9"><v>1000000000000000.5</v></c></row></sheetData></worksheet>"#;
        let bytes = archive(&[
            ("[Content_Types].xml", br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/></Types>"#),
            ("_rels/.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId0" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#),
            ("xl/workbook.xml", workbook.as_bytes()),
            ("xl/styles.xml", styles.as_bytes()),
            ("xl/_rels/workbook.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#),
            ("xl/worksheets/sheet1.xml", sheet.as_bytes()),
        ]);
        let model = parse_spreadsheet(&bytes, ".xlsx").expect("formatted XLSX");
        let values = model.sheets[0]
            .cells
            .iter()
            .map(|cell| cell.value.as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            values,
            [
                "2.68",
                "2.67",
                "2026-01-01 13:00:00",
                "Thursday, January 1, 2026",
                "36:00:00",
                "1  5/8 ",
                "125.0K",
                "$1,234.50",
                "1E+15",
            ]
        );

        let workbook_1904 = workbook.replace("<sheets>", "<workbookPr date1904=\"1\"/><sheets>");
        let epoch_sheet = r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><dimension ref="A1:A1"/><sheetData><row r="1"><c r="A1" s="3"><v>0</v></c></row></sheetData></worksheet>"#;
        let bytes_1904 = archive(&[
            ("[Content_Types].xml", br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/></Types>"#),
            ("_rels/.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId0" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#),
            ("xl/workbook.xml", workbook_1904.as_bytes()),
            ("xl/styles.xml", styles.as_bytes()),
            ("xl/_rels/workbook.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#),
            ("xl/worksheets/sheet1.xml", epoch_sheet.as_bytes()),
        ]);
        let model_1904 = parse_spreadsheet(&bytes_1904, ".xlsx").expect("1904 XLSX");
        assert_eq!(model_1904.sheets[0].cells[0].value, "1904-01-01 00:00:00");
    }

    #[test]
    fn office_preview_delimited_limits_rows_and_columns() {
        let row = (0..51)
            .map(|index| index.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let csv_text = std::iter::repeat_n(row, 201).collect::<Vec<_>>().join("\n");
        let model = parse_spreadsheet(csv_text.as_bytes(), ".csv").expect("large CSV");
        assert!(model.limited);
        assert_eq!(
            (model.sheets[0].row_count, model.sheets[0].column_count),
            (200, 50)
        );
        assert_eq!(model.sheets[0].cells.len(), 200 * 50);
    }

    #[test]
    fn office_preview_pptx_reads_unicode_text_and_rejects_malformed_archives() {
        let bytes = archive(&[
            ("ppt/presentation.xml", br#"<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><p:sldSz cx="12192000" cy="6858000"/><p:sldIdLst><p:sldId id="1" r:id="rId1"/></p:sldIdLst></p:presentation>"#),
            ("ppt/_rels/presentation.xml.rels", br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Target="slides/slide1.xml"/></Relationships>"#),
            ("ppt/slides/slide1.xml", r#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="5000000" cy="800000"/></a:xfrm><a:solidFill><a:srgbClr val="A1B2C3"/></a:solidFill></p:spPr><p:txBody><a:p><a:r><a:t>中文投影片</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#.as_bytes()),
        ]);
        let model = parse_presentation(&bytes).expect("PPTX");
        assert_eq!((model.width, model.height), (1280, 720));
        assert_eq!(
            model.slides[0].elements[0].text.as_deref(),
            Some("中文投影片")
        );
        assert_eq!(model.slides[0].elements[0].width, 525);
        assert_eq!(
            model.slides[0].elements[0].fill_color.as_deref(),
            Some("#A1B2C3")
        );
        assert_eq!(
            parse_presentation(b"not a pptx").unwrap_err(),
            "Malformed PPTX archive."
        );
    }
}
