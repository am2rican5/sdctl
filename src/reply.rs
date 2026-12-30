//! Old notes stay on screen. Skydive moves and shrinks them, and draws new notes across them.

use std::io::Cursor;

use anyhow::Result;
use image::imageops::{self, FilterType};
use image::{GrayAlphaImage, GrayImage, ImageFormat, Luma, LumaA, Pixel, RgbaImage};

use crate::platform;

const MIN_CONTRAST: u8 = 64;

const MIN_OPACITY: u8 = 160;
const MAX_SHADOW_OPACITY: u8 = 64;

#[derive(Debug, Clone, PartialEq)]
struct Line {
    text: String,
    area: Area,
}

#[derive(Debug, Clone, PartialEq)]
struct Area {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Area {
    fn right(&self) -> u32 {
        self.x + self.width
    }

    fn bottom(&self) -> u32 {
        self.y + self.height
    }

    fn pixels(&self) -> impl Iterator<Item = (u32, u32)> + use<> {
        let columns = self.x..self.right();
        (self.y..self.bottom()).flat_map(move |y| columns.clone().map(move |x| (x, y)))
    }

    fn grown(&self, margin: u32, (width, height): (u32, u32)) -> Area {
        let (x, y) = (self.x.saturating_sub(margin), self.y.saturating_sub(margin));
        Area {
            x,
            y,
            width: (self.right() + margin).min(width) - x,
            height: (self.bottom() + margin).min(height) - y,
        }
    }

    fn distance(&self, other: &Area) -> u32 {
        self.x.abs_diff(other.x) + self.y.abs_diff(other.y)
    }
}

pub fn read(now: &RgbaImage, before: Option<&RgbaImage>) -> Result<String> {
    let mut now = flatten(now);
    let mut old = Vec::new();
    if let Some(before) = before
        .map(flatten)
        .filter(|before| before.dimensions() == now.dimensions())
    {
        old = notes(&before)
            .iter()
            .map(|note| lines(&before, note))
            .collect::<Result<Vec<_>>>()?
            .concat();
        old.retain(|line| !erase(&line.area, &before, &mut now));
    }
    let mut new = notes(&now)
        .iter()
        .map(|note| lines(&now, note))
        .collect::<Result<Vec<_>>>()?;
    remove(&old, &mut new);

    let texts: Vec<String> = new
        .iter()
        .filter(|lines| !lines.is_empty())
        .map(|lines| text(lines))
        .collect();
    Ok(texts.join("\n\n"))
}

fn flatten(capture: &RgbaImage) -> GrayAlphaImage {
    GrayAlphaImage::from_fn(capture.width(), capture.height(), |x, y| {
        let pixel = capture.get_pixel(x, y);
        let (shade, alpha) = (u32::from(pixel.to_luma()[0]), u32::from(pixel[3]));
        LumaA([
            ((shade * alpha + 128 * (255 - alpha)) / 255) as u8,
            pixel[3],
        ])
    })
}

fn notes(image: &GrayAlphaImage) -> Vec<Area> {
    const REACH: usize = 2;
    let (width, height) = image.dimensions();
    let tile = (height / 128).max(1);
    let (columns, rows) = (
        width.div_ceil(tile) as usize,
        height.div_ceil(tile) as usize,
    );
    let mut drawn = vec![false; columns * rows];
    for (x, y, pixel) in image.enumerate_pixels() {
        if pixel[1] > MAX_SHADOW_OPACITY {
            drawn[(y / tile) as usize * columns + (x / tile) as usize] = true;
        }
    }

    let mut areas = Vec::new();
    for start in 0..drawn.len() {
        if !std::mem::take(&mut drawn[start]) {
            continue;
        }
        let (mut left, mut right, mut top, mut bottom) = (columns, 0, rows, 0);
        let mut queue = vec![start];
        while let Some(index) = queue.pop() {
            let (column, row) = (index % columns, index / columns);
            (left, right) = (left.min(column), right.max(column));
            (top, bottom) = (top.min(row), bottom.max(row));
            for row in row.saturating_sub(REACH)..=(row + REACH).min(rows - 1) {
                for column in column.saturating_sub(REACH)..=(column + REACH).min(columns - 1) {
                    let near = row * columns + column;
                    if std::mem::take(&mut drawn[near]) {
                        queue.push(near);
                    }
                }
            }
        }
        let (x, y) = (
            left.saturating_sub(1) as u32 * tile,
            top.saturating_sub(1) as u32 * tile,
        );
        areas.push(Area {
            x,
            y,
            width: ((right + 2) as u32 * tile).min(width) - x,
            height: ((bottom + 2) as u32 * tile).min(height) - y,
        });
    }
    areas
}

/// Reads a note line by line. Given more than one, text recognition misses short lines or takes a
/// stack of them for vertical writing.
fn lines(image: &GrayAlphaImage, note: &Area) -> Result<Vec<Line>> {
    let paper = paper(image, note);
    let mut lines = Vec::new();
    for area in ink(image, note, paper) {
        let margin = area.height.max(16);
        let mut line = GrayImage::from_pixel(
            area.width + 2 * margin,
            area.height + 2 * margin,
            Luma([paper]),
        );
        for (x, y) in area.pixels() {
            line.put_pixel(
                x - area.x + margin,
                y - area.y + margin,
                Luma([image.get_pixel(x, y)[0]]),
            );
        }
        // Text on a display without Retina resolution is otherwise too small to read reliably.
        let line = imageops::resize(
            &line,
            line.width() * 3,
            line.height() * 3,
            FilterType::CatmullRom,
        );
        let mut png = Cursor::new(Vec::new());
        line.write_to(&mut png, ImageFormat::Png)?;
        let text = platform::recognize_line(png.get_ref())?;
        if !text.is_empty() {
            lines.push(Line { text, area });
        }
    }
    Ok(lines)
}

fn paper(image: &GrayAlphaImage, note: &Area) -> u8 {
    let pixels = || note.pixels().map(|(x, y)| image.get_pixel(x, y));
    let opaque = || pixels().filter(|pixel| pixel[1] > MIN_OPACITY);
    // Glyphs alone cover far less of a note than a bubble does.
    let has_bubble = opaque().count() * 3 > pixels().count();
    if has_bubble {
        most_common(opaque().map(|pixel| pixel[0]))
    } else {
        most_common(pixels().map(|pixel| pixel[0]))
    }
}

fn ink(image: &GrayAlphaImage, note: &Area, paper: u8) -> Vec<Area> {
    let gap = image.height() / 256;
    let contrast = |x, y| image.get_pixel(x, y)[0].abs_diff(paper);
    let mut lines: Vec<Area> = Vec::new();
    for y in note.y..note.bottom() {
        // Text has paper on both sides. The rim of a bubble and its surroundings do not.
        let mut blank = (note.x..note.right()).filter(|&x| contrast(x, y) < MIN_CONTRAST / 4);
        let Some(first) = blank.next() else { continue };
        let last = blank.next_back().unwrap_or(first);
        let mut ink = (first..last)
            .filter(|&x| contrast(x, y) > MIN_CONTRAST && image.get_pixel(x, y)[1] > MIN_OPACITY);
        let Some(left) = ink.next() else { continue };
        let right = ink.next_back().unwrap_or(left) + 1;
        match lines.last_mut() {
            Some(line) if y - line.bottom() <= gap => {
                let right = right.max(line.right());
                line.x = line.x.min(left);
                line.width = right - line.x;
                line.height = y + 1 - line.y;
            }
            _ => lines.push(Area {
                x: left,
                y,
                width: right - left,
                height: 1,
            }),
        }
    }
    lines
}

fn erase(line: &Area, before: &GrayAlphaImage, now: &mut GrayAlphaImage) -> bool {
    let shade = |image: &GrayAlphaImage, x, y| image.get_pixel(x, y)[0];
    let around = line.grown(line.height / 2, before.dimensions());
    let paper_before = most_common(around.pixels().map(|(x, y)| shade(before, x, y)));
    let paper_now = most_common(around.pixels().map(|(x, y)| shade(now, x, y)));
    let area = line.grown(2, before.dimensions());

    // Compared by contrast, because notes switch between black and white with what is behind them.
    let glyphs: Vec<_> = area
        .pixels()
        .filter(|&(x, y)| shade(before, x, y).abs_diff(paper_before) > MIN_CONTRAST)
        .collect();
    let kept = glyphs
        .iter()
        .filter(|&&(x, y)| shade(now, x, y).abs_diff(paper_now) > MIN_CONTRAST)
        .count();
    if kept * 4 < glyphs.len() * 3 {
        return false;
    }

    for y in area.y..area.bottom() {
        let is_glyph = |x: &u32| shade(before, *x, y).abs_diff(paper_before) > MIN_CONTRAST / 4;
        for x in (area.x..area.right()).filter(is_glyph) {
            let left = (area.x..x).rev().find(|x| !is_glyph(x));
            let right = (x..area.right()).find(|x| !is_glyph(x));
            // The neighbor that differs more is what the glyph was drawn on; the other can be new text.
            let neighbors = [left, right]
                .into_iter()
                .flatten()
                .map(|x| *now.get_pixel(x, y));
            let glyph = shade(now, x, y);
            if let Some(pixel) = neighbors.max_by_key(|pixel| pixel[0].abs_diff(glyph)) {
                now.put_pixel(x, y, pixel);
            }
        }
    }
    true
}

fn most_common(shades: impl Iterator<Item = u8>) -> u8 {
    let mut counts = [0u32; 256];
    shades.for_each(|shade| counts[usize::from(shade)] += 1);
    let similar = |shade: u8| -> u32 {
        counts[usize::from(shade.saturating_sub(4))..=usize::from(shade.saturating_add(4))]
            .iter()
            .sum()
    };
    (0..=255)
        .max_by_key(|&shade| (similar(shade), counts[usize::from(shade)]))
        .unwrap_or(128)
}

fn remove(old: &[Line], notes: &mut [Vec<Line>]) {
    for old in old {
        let moved = notes
            .iter()
            .enumerate()
            .flat_map(|(note, lines)| {
                lines
                    .iter()
                    .enumerate()
                    .map(move |(index, line)| (note, index, line))
            })
            .filter(|(_, _, line)| line.text == old.text)
            .min_by_key(|(_, _, line)| line.area.distance(&old.area))
            .map(|(note, index, _)| (note, index));
        if let Some((note, index)) = moved {
            notes[note].remove(index);
        }
    }
}

fn text(lines: &[Line]) -> String {
    let mut text = String::new();
    let mut previous: Option<&Area> = None;
    for Line { text: line, area } in lines {
        if let Some(previous) = previous {
            let paragraph = area.y - previous.bottom() > previous.height * 3 / 2;
            text.push_str(if paragraph { "\n\n" } else { "\n" });
        }
        text.push_str(line);
        previous = Some(area);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAR: LumaA<u8> = LumaA([128, 0]);
    const WHITE: LumaA<u8> = LumaA([255, 255]);
    const BLACK: LumaA<u8> = LumaA([0, 255]);

    fn line(text: &str, x: u32, y: u32) -> Line {
        Line {
            text: text.into(),
            area: Area {
                x,
                y,
                width: 50,
                height: 10,
            },
        }
    }

    fn strokes(columns: &[u32]) -> GrayAlphaImage {
        GrayAlphaImage::from_fn(100, 20, |x, _| match x {
            0..5 | 95.. => CLEAR,
            _ if columns.contains(&x) => BLACK,
            _ => WHITE,
        })
    }

    #[test]
    fn erases_old_text_under_new_text_but_not_a_note_that_was_replaced() {
        let old = Area {
            x: 10,
            y: 2,
            width: 31,
            height: 16,
        };
        let before = strokes(&[10, 20, 30, 40]);
        let all_rows = Area {
            y: 0,
            height: 20,
            ..old.clone()
        };

        let mut drawn_across = strokes(&[10, 15, 20, 21, 30, 40]);
        assert!(erase(&all_rows, &before, &mut drawn_across));
        assert_eq!(drawn_across, strokes(&[15, 21]));

        let mut replaced = strokes(&[10, 15, 35, 50]);
        assert!(!erase(&old, &before, &mut replaced));
        assert_eq!(replaced, strokes(&[10, 15, 35, 50]));
    }

    #[test]
    fn splits_lines_without_taking_the_rim_of_a_bubble_for_text() {
        let image = GrayAlphaImage::from_fn(100, 300, |x, y| match (x, y) {
            (0..5, _) | (95.., _) | (_, 0..5) | (_, 295..) => CLEAR,
            (5, _) | (94, _) => BLACK,
            (20..60, 50..70) | (30..80, 100..120) => BLACK,
            _ => WHITE,
        });
        let note = Area {
            x: 0,
            y: 0,
            width: 100,
            height: 300,
        };

        let expected = [
            Area {
                x: 20,
                y: 50,
                width: 40,
                height: 20,
            },
            Area {
                x: 30,
                y: 100,
                width: 50,
                height: 20,
            },
        ];
        assert_eq!(ink(&image, &note, 255), expected);
    }

    #[test]
    fn removes_moved_old_lines_once_and_keeps_a_repeated_answer() {
        let old = [line("pong", 100, 100), line("gone", 100, 120)];
        let mut notes = [
            vec![line("pong", 400, 300), line("new", 400, 320)],
            vec![line("pong", 110, 130)],
        ];

        remove(&old, &mut notes);

        assert_eq!(
            notes,
            [vec![line("pong", 400, 300), line("new", 400, 320)], vec![]]
        );
    }

    #[test]
    fn separates_paragraphs() {
        assert_eq!(
            text(&[line("a", 0, 0), line("b", 0, 15), line("c", 0, 60)]),
            "a\nb\n\nc"
        );
    }
}
