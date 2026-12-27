use crate::display_node::DisplayNode;
use crate::node::FileTime;
use crate::theme::Palette;

use lscolors::{LsColors, Style};
use nu_ansi_term::Color::{DarkGray, Red};

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use stfu8::encode_u8;

use chrono::{Local, MappedLocalTime, TimeZone, Utc};
use std::cmp::max;
use std::cmp::min;
use std::fs;
use std::io::{self, Write};
use std::iter::repeat_n;
use std::path::Path;
use thousands::Separable;

pub static SI_UNITS: [&str; 5] = ["P", "T", "G", "M", "K"];
pub static IEC_UNITS: [&str; 5] = ["Pi", "Ti", "Gi", "Mi", "Ki"];
static BLOCKS: [char; 5] = ['█', '▓', '▒', '░', ' '];
// Modern bars: a partial cell is drawn with one of these left-aligned eighths
static EIGHTHS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
static FULL_BLOCK: char = '█';
static TRACK: char = '─';
const FILETIME_SHOW_LENGTH: usize = 19;

pub struct InitialDisplayData {
    pub short_paths: bool,
    pub is_reversed: bool,
    pub colors_on: bool,
    pub dim: bool,
    pub by_filecount: bool,
    pub by_filetime: Option<FileTime>,
    pub is_screen_reader: bool,
    pub output_format: String,
    pub bars_on_right: bool,
    /// Reproduce the original upstream output exactly
    pub classic: bool,
    /// Colors for the modern look (plain when colors are off)
    pub palette: Palette,
    /// The paths that were scanned, for the header line of the modern look
    pub scanned_paths: Vec<String>,
}

pub struct DisplayData {
    pub initial: InitialDisplayData,
    pub num_chars_needed_on_left_most: usize,
    pub base_size: u64,
    pub longest_string_length: usize,
    pub ls_colors: LsColors,
}

impl DisplayData {
    fn get_tree_chars(&self, was_i_last: bool, has_children: bool) -> &'static str {
        if self.is_modern() {
            // Same widths as the classic characters, with rounded corners
            return match (self.initial.is_reversed, was_i_last, has_children) {
                (true, true, true) => "╭─┴",
                (true, true, false) => "╭──",
                (true, false, true) => "├─┴",
                (true, false, false) => "├──",
                (false, true, true) => "╰─┬",
                (false, true, false) => "╰──",
                (false, false, true) => "├─┬",
                (false, false, false) => "├──",
            };
        }
        match (self.initial.is_reversed, was_i_last, has_children) {
            (true, true, true) => "┌─┴",
            (true, true, false) => "┌──",
            (true, false, true) => "├─┴",
            (true, false, false) => "├──",
            (false, true, true) => "└─┬",
            (false, true, false) => "└──",
            (false, false, true) => "├─┬",
            (false, false, false) => "├──",
        }
    }

    /// The modern look is used unless --classic is set. Screen reader output
    /// always keeps its original format.
    fn is_modern(&self) -> bool {
        !self.initial.classic && !self.initial.is_screen_reader
    }

    fn is_biggest(&self, num_siblings: usize, max_siblings: u64) -> bool {
        if self.initial.is_reversed {
            num_siblings == (max_siblings - 1) as usize
        } else {
            num_siblings == 0
        }
    }

    fn is_last(&self, num_siblings: usize, max_siblings: u64) -> bool {
        if self.initial.is_reversed {
            num_siblings == 0
        } else {
            num_siblings == (max_siblings - 1) as usize
        }
    }

    fn percent_size(&self, node: &DisplayNode) -> f32 {
        let result = node.size as f32 / self.base_size as f32;
        if result.is_normal() { result } else { 0.0 }
    }
}

struct DrawData<'a> {
    indent: String,
    percent_bar: String,
    display_data: &'a DisplayData,
}

impl DrawData<'_> {
    fn get_new_indent(&self, has_children: bool, was_i_last: bool) -> String {
        let chars = self.display_data.get_tree_chars(was_i_last, has_children);
        self.indent.to_string() + chars
    }

    // TODO: can we test this?
    fn generate_bar(&self, node: &DisplayNode, level: usize) -> String {
        if self.display_data.initial.is_screen_reader {
            return level.to_string();
        }
        if self.display_data.is_modern() {
            // The modern bar is drawn from the node's share when the line is
            // formatted: here we only pass the bar width on to the children.
            return self.percent_bar.clone();
        }
        let chars_in_bar = self.percent_bar.chars().count();
        let num_bars = chars_in_bar as f32 * self.display_data.percent_size(node);
        let mut num_not_my_bar = (chars_in_bar as i32) - num_bars as i32;

        let mut new_bar = "".to_string();
        let idx = 5 - level.clamp(1, 4);

        let itr: Box<dyn Iterator<Item = char>> = if self.display_data.initial.bars_on_right {
            Box::new(self.percent_bar.chars())
        } else {
            Box::new(self.percent_bar.chars().rev())
        };

        // The first 'num_not_my_bar' cells are not this node's share. Test
        // before counting the cell, or every bar is one block too long (and
        // an empty entry gets a block).
        for c in itr {
            if num_not_my_bar <= 0 {
                new_bar.push(BLOCKS[0]);
            } else if c == BLOCKS[0] {
                new_bar.push(BLOCKS[idx]);
            } else {
                new_bar.push(c);
            }
            num_not_my_bar -= 1;
        }
        if self.display_data.initial.bars_on_right {
            new_bar
        } else {
            new_bar.chars().rev().collect()
        }
    }
}

pub fn draw_it(
    idd: InitialDisplayData,
    root_node: &DisplayNode,
    no_percent_bars: bool,
    terminal_width: usize,
    skip_total: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let num_chars_needed_on_left_most = if idd.by_filecount {
        let max_size = root_node.size;
        max_size.separate_with_commas().chars().count()
    } else if idd.by_filetime.is_some() {
        // Years after 9999 print as '+11476-..', longer than the usual width
        max(
            FILETIME_SHOW_LENGTH,
            find_biggest_size_str_by(root_node, &|size| {
                get_pretty_file_modified_time(size as i64)
            }),
        )
    } else {
        find_biggest_size_str(root_node, &idd.output_format)
    };

    // A terminal too narrow for the size column gets no room for names
    // (they are trimmed to '…') rather than a panic
    let allowed_width = terminal_width.saturating_sub(num_chars_needed_on_left_most + 2);
    let num_indent_chars = 3;
    let longest_string_length =
        find_longest_dir_name(root_node, num_indent_chars, allowed_width, &idd);

    let max_bar_length = if no_percent_bars || longest_string_length + 7 >= allowed_width {
        0
    } else {
        allowed_width - longest_string_length - 7
    };

    let first_size_bar = repeat_n(BLOCKS[0], max_bar_length).collect();

    let display_data = DisplayData {
        initial: idd,
        num_chars_needed_on_left_most,
        base_size: root_node.size,
        longest_string_length,
        ls_colors: LsColors::from_env().unwrap_or_default(),
    };
    let draw_data = DrawData {
        indent: "".to_string(),
        percent_bar: first_size_bar,
        display_data: &display_data,
    };

    if display_data.is_modern() && !skip_total {
        writeln!(
            out,
            "{}",
            header_line(root_node, &display_data, terminal_width)
        )?;
    }

    if !skip_total {
        display_node(root_node, &draw_data, true, true, out)
    } else {
        for (count, c) in root_node
            .get_children_from_node(draw_data.display_data.initial.is_reversed)
            .enumerate()
        {
            let is_biggest = display_data.is_biggest(count, root_node.num_siblings());
            let was_i_last = display_data.is_last(count, root_node.num_siblings());
            display_node(c, &draw_data, is_biggest, was_i_last, out)?;
        }
        Ok(())
    }
}

fn find_biggest_size_str(node: &DisplayNode, output_format: &str) -> usize {
    find_biggest_size_str_by(node, &|size| human_readable_number(size, output_format))
}

/// The widest size column of the tree, with `text` turning a size into its text
fn find_biggest_size_str_by(node: &DisplayNode, text: &dyn Fn(u64) -> String) -> usize {
    let mut mx = text(node.size).chars().count();
    for n in node.children.iter() {
        mx = max(mx, find_biggest_size_str_by(n, text));
    }
    mx
}

fn find_longest_dir_name(
    node: &DisplayNode,
    indent: usize,
    terminal: usize,
    idd: &InitialDisplayData,
) -> usize {
    let printable_name = get_printable_name(&node.name, idd.short_paths);

    let longest = if idd.is_screen_reader {
        UnicodeWidthStr::width(&*printable_name) + 1
    } else {
        min(
            UnicodeWidthStr::width(&*printable_name) + 1 + indent,
            terminal,
        )
    };

    // each none root tree drawing is 2 more chars, hence we increment indent by 2
    node.children
        .iter()
        .map(|c| find_longest_dir_name(c, indent + 2, terminal, idd))
        .fold(longest, max)
}

fn display_node(
    node: &DisplayNode,
    draw_data: &DrawData,
    is_biggest: bool,
    is_last: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    // hacky way of working out how deep we are in the tree
    let indent = draw_data.get_new_indent(!node.children.is_empty(), is_last);
    let level = ((indent.chars().count() - 1) / 2) - 1;
    let bar_text = draw_data.generate_bar(node, level);

    let to_print = format_string(node, &indent, &bar_text, is_biggest, draw_data.display_data);

    if !draw_data.display_data.initial.is_reversed {
        writeln!(out, "{to_print}")?
    }

    let dd = DrawData {
        indent: clean_indentation_string(&indent),
        percent_bar: bar_text,
        display_data: draw_data.display_data,
    };

    let num_siblings = node.num_siblings();

    for (count, c) in node
        .get_children_from_node(draw_data.display_data.initial.is_reversed)
        .enumerate()
    {
        let is_biggest = dd.display_data.is_biggest(count, num_siblings);
        let was_i_last = dd.display_data.is_last(count, num_siblings);
        display_node(c, &dd, is_biggest, was_i_last, out)?;
    }

    if draw_data.display_data.initial.is_reversed {
        writeln!(out, "{to_print}")?
    }
    Ok(())
}

fn clean_indentation_string(s: &str) -> String {
    let mut is: String = s.into();
    // Rounded corners of the modern look (before the
    // partial "─┴" and "─┬" replacements below)
    is = is.replace("╭─┴", "  ");
    is = is.replace("╭──", "  ");
    is = is.replace("╰─┬", "  ");
    is = is.replace("╰──", "  ");
    // For reversed:
    is = is.replace("┌─┴", "  ");
    is = is.replace("┌──", "  ");
    is = is.replace("├─┴", "│ ");
    is = is.replace("─┴", " ");
    // For normal
    is = is.replace("└─┬", "  ");
    is = is.replace("└──", "  ");
    is = is.replace("├─┬", "│ ");
    is = is.replace("─┬", " ");
    // For both
    is = is.replace("├──", "│ ");
    is
}

pub fn get_printable_name<P: AsRef<Path>>(dir_name: &P, short_paths: bool) -> String {
    let dir_name = dir_name.as_ref();
    let printable_name = {
        if short_paths {
            match dir_name.parent() {
                Some(prefix) => match dir_name.strip_prefix(prefix) {
                    Ok(base) => base,
                    Err(_) => dir_name,
                },
                None => dir_name,
            }
        } else {
            dir_name
        }
    };
    encode_u8(printable_name.display().to_string().as_bytes())
}

fn pad_or_trim_filename(node: &DisplayNode, indent: &str, display_data: &DisplayData) -> String {
    let (name, padding) = name_and_padding(node, indent, display_data);
    name + padding.as_str()
}

/// The printable name, and the spaces to add after it so the bar chart lines up
fn name_and_padding(
    node: &DisplayNode,
    indent: &str,
    display_data: &DisplayData,
) -> (String, String) {
    let name = get_printable_name(&node.name, display_data.initial.short_paths);
    // The name is trimmed when even a tree this deep does not fit
    let room = display_data
        .longest_string_length
        .saturating_sub(UnicodeWidthStr::width(indent) + 1);
    let name = trim_to_width(name, room);
    let indent_and_name = format!("{indent} {name}");
    let width = UnicodeWidthStr::width(&*indent_and_name);

    let padding = " ".repeat(display_data.longest_string_length.saturating_sub(width));
    (name, padding)
}

fn maybe_trim_filename(name_in: String, indent: &str, display_data: &DisplayData) -> String {
    let indent_length = UnicodeWidthStr::width(indent);
    let max_size = display_data
        .longest_string_length
        .saturating_sub(indent_length);
    trim_to_width(name_in, max_size)
}

/// Trim a name to `max_size` columns, marking the cut with '..', or with '…'
/// when there is less room than that. A name is never trimmed away entirely,
/// so a tree deeper than the terminal is wide gets lines that overflow
/// instead of a panic.
fn trim_to_width(name_in: String, max_size: usize) -> String {
    if UnicodeWidthStr::width(&*name_in) <= max_size {
        return name_in;
    }
    if max_size < 2 {
        return "…".to_string();
    }
    // Truncate by display width, not by char count: wide characters (CJK,
    // emoji) take 2 columns each, so taking 'n' chars can overflow the line.
    let mut width_left = max_size - 2;
    let mut name = String::new();
    for c in name_in.chars() {
        let char_width = UnicodeWidthChar::width(c).unwrap_or(0);
        if char_width > width_left {
            break;
        }
        width_left -= char_width;
        name.push(c);
    }
    name + ".."
}

pub fn format_string(
    node: &DisplayNode,
    indent: &str,
    bars: &str,
    is_biggest: bool,
    display_data: &DisplayData,
) -> String {
    if display_data.is_modern() {
        return format_string_modern(node, indent, bars.chars().count(), is_biggest, display_data);
    }
    let (percent, name_and_padding) = get_name_percent(node, indent, bars, display_data);
    let pretty_size = get_pretty_size(node, is_biggest, display_data);
    let pretty_name = get_pretty_name(node, name_and_padding, display_data);
    // we can clean this and the method below somehow, not sure yet
    if display_data.initial.is_screen_reader {
        // if screen_reader then bars is 'depth'
        format!("{pretty_name} {bars} {pretty_size}{percent}")
    } else if display_data.initial.by_filetime.is_some() {
        format!("{pretty_size} {indent}{pretty_name}")
    } else {
        format!("{pretty_size} {indent} {pretty_name}{percent}")
    }
}

fn get_name_percent(
    node: &DisplayNode,
    indent: &str,
    bar_chart: &str,
    display_data: &DisplayData,
) -> (String, String) {
    if display_data.initial.is_screen_reader {
        let percent = display_data.percent_size(node) * 100.0;
        let percent_size_str = format!("{percent:.0}%");
        let percents = format!(" {percent_size_str:>4}",);
        let name = pad_or_trim_filename(node, "", display_data);
        (percents, name)
    // Bar chart being empty may come from either config or the screen not being wide enough
    } else if !bar_chart.is_empty() {
        let percent = display_data.percent_size(node) * 100.0;
        let percent_size_str = format!("{percent:.0}%");
        let colored_bar = if display_data.initial.dim {
            format!("{}", DarkGray.paint(bar_chart))
        } else {
            bar_chart.to_string()
        };
        let percents = format!("│{colored_bar} │ {percent_size_str:>4}");
        let name_and_padding = pad_or_trim_filename(node, indent, display_data);
        (percents, name_and_padding)
    } else {
        let n = get_printable_name(&node.name, display_data.initial.short_paths);
        let name = maybe_trim_filename(n, indent, display_data);
        ("".into(), name)
    }
}

fn size_text(size: u64, display_data: &DisplayData) -> String {
    if display_data.initial.by_filecount {
        size.separate_with_commas()
    } else if display_data.initial.by_filetime.is_some() {
        get_pretty_file_modified_time(size as i64)
    } else {
        human_readable_number(size, &display_data.initial.output_format)
    }
}

fn get_pretty_size(node: &DisplayNode, is_biggest: bool, display_data: &DisplayData) -> String {
    let output = size_text(node.size, display_data);
    let spaces_to_add = display_data
        .num_chars_needed_on_left_most
        .saturating_sub(output.chars().count());
    let output = " ".repeat(spaces_to_add) + output.as_str();

    if is_biggest && display_data.initial.colors_on {
        format!("{}", Red.paint(output))
    } else {
        output
    }
}

/// One line of the modern look:
/// `size ╭── name<padding>  ████▍────── 42%`
/// It is exactly as wide as the classic line, so the same width maths apply.
fn format_string_modern(
    node: &DisplayNode,
    indent: &str,
    bar_width: usize,
    is_biggest: bool,
    display_data: &DisplayData,
) -> String {
    let palette = &display_data.initial.palette;
    let size = get_modern_size(node, is_biggest, display_data);
    let tree = palette.connector().paint(indent);

    // Bar chart width being 0 may come from either config or the screen not
    // being wide enough. A file time is not a share of anything: no bar.
    if bar_width == 0 || display_data.initial.by_filetime.is_some() {
        let n = get_printable_name(&node.name, display_data.initial.short_paths);
        let name = maybe_trim_filename(n, indent, display_data);
        let name = get_pretty_name(node, name, display_data);
        return format!("{size} {tree} {name}");
    }

    let (name, padding) = name_and_padding(node, indent, display_data);
    let name = get_pretty_name(node, name, display_data);
    let share = display_data.percent_size(node);
    let bar = draw_modern_bar(
        share,
        node.size > 0,
        bar_width,
        display_data.initial.bars_on_right,
        palette,
    );
    let percent = format!("{:>5}", format_percent(share * 100.0));
    let percent = palette.share(share).paint(percent);
    format!("{size} {tree} {name}{padding}  {bar} {percent}")
}

/// Percent with one decimal below 10%, otherwise a whole number
fn format_percent(percent: f32) -> String {
    let one_decimal = format!("{percent:.1}");
    if percent < 10.0 && one_decimal != "10.0" {
        format!("{one_decimal}%")
    } else {
        format!("{percent:.0}%")
    }
}

/// How a bar of `width` cells is split: (full cells, eighths in the partial
/// cell (0 if none), empty track cells). The three always add up to `width`.
fn bar_cells(share: f32, non_empty: bool, width: usize) -> (usize, usize, usize) {
    let share = if share.is_finite() {
        share.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let total_eighths = width * 8;
    let mut eighths = min(
        (share * total_eighths as f32).round() as usize,
        total_eighths,
    );
    // Anything with a size gets at least a sliver
    if eighths == 0 && non_empty && width > 0 {
        eighths = 1;
    }
    let full = eighths / 8;
    let partial = eighths % 8;
    let track = width - full - usize::from(partial > 0);
    (full, partial, track)
}

fn draw_modern_bar(
    share: f32,
    non_empty: bool,
    width: usize,
    bars_on_right: bool,
    palette: &Palette,
) -> String {
    let (full, partial, track) = bar_cells(share, non_empty, width);
    let mut fill = FULL_BLOCK.to_string().repeat(full);
    if bars_on_right {
        // Filled from the right: only the 1/8 and 1/2 right blocks exist
        let partial = match partial {
            0 => "",
            1 | 2 => "▕",
            3..=5 => "▐",
            _ => "█",
        };
        fill.insert_str(0, partial);
    } else if partial > 0 {
        fill.push(EIGHTHS[partial]);
    }
    let fill = paint_non_empty(palette.share(share), fill);
    let track = paint_non_empty(palette.track(), TRACK.to_string().repeat(track));
    if bars_on_right {
        track + &fill
    } else {
        fill + &track
    }
}

/// Paint a string, without escape codes when it is empty
fn paint_non_empty(style: nu_ansi_term::Style, s: String) -> String {
    if s.is_empty() {
        s
    } else {
        style.paint(s).to_string()
    }
}

/// The size column of the modern look: the number in the normal color (bold
/// for the biggest entry) and the unit suffix dimmed.
fn get_modern_size(node: &DisplayNode, is_biggest: bool, display_data: &DisplayData) -> String {
    let palette = &display_data.initial.palette;
    let output = size_text(node.size, display_data);
    let spaces_to_add = display_data
        .num_chars_needed_on_left_most
        .saturating_sub(output.chars().count());

    let (number, unit) =
        if display_data.initial.by_filecount || display_data.initial.by_filetime.is_some() {
            (output.as_str(), "")
        } else {
            let split = output
                .find(|c: char| c.is_ascii_alphabetic())
                .unwrap_or(output.len());
            output.split_at(split)
        };
    let number_style = if is_biggest {
        palette.bold()
    } else {
        nu_ansi_term::Style::new()
    };
    let unit = if unit.is_empty() {
        String::new()
    } else {
        palette.faint().paint(unit).to_string()
    };
    format!(
        "{}{}{unit}",
        " ".repeat(spaces_to_add),
        number_style.paint(number)
    )
}

/// The line above the tree: which paths were scanned and their total
fn header_line(root: &DisplayNode, display_data: &DisplayData, terminal_width: usize) -> String {
    let palette = &display_data.initial.palette;
    let total_label = if display_data.initial.by_filetime.is_some() {
        "newest"
    } else {
        "total"
    };
    let total = size_text(root.size, display_data);
    let total_part = format!(
        "{} {}",
        palette.faint().paint(total_label),
        palette.bold().paint(&total)
    );
    let total_width = total_label.len() + 1 + UnicodeWidthStr::width(total.as_str());

    let paths = &display_data.initial.scanned_paths;
    if paths.is_empty() {
        return total_part;
    }
    let path_label = if paths.len() > 1 { "paths" } else { "path" };
    let joined = paths
        .iter()
        .map(|p| encode_u8(p.as_bytes()))
        .collect::<Vec<String>>()
        .join(", ");

    // "<label> <paths>  <total part>"
    let room = terminal_width.saturating_sub(path_label.len() + 1 + 2 + total_width);
    let shown = if UnicodeWidthStr::width(joined.as_str()) <= room {
        joined
    } else if room >= 2 {
        // Truncate by display width, leaving a column for the ellipsis
        let mut width_left = room - 1;
        let mut cut = String::new();
        for c in joined.chars() {
            let char_width = UnicodeWidthChar::width(c).unwrap_or(0);
            if char_width > width_left {
                break;
            }
            width_left -= char_width;
            cut.push(c);
        }
        cut + "…"
    } else {
        return total_part;
    };
    format!(
        "{} {}  {total_part}",
        palette.faint().paint(path_label),
        palette.bold().paint(shown)
    )
}

pub fn get_pretty_file_modified_time(timestamp: i64) -> String {
    let datetime = match Utc.timestamp_opt(timestamp, 0) {
        MappedLocalTime::Single(dt) => dt,
        MappedLocalTime::Ambiguous(dt, _) => dt,
        MappedLocalTime::None => {
            // Fallback gracefully instead of panicking
            Utc.timestamp_opt(0, 0).unwrap()
        }
    };
    let local_datetime = datetime.with_timezone(&Local);

    local_datetime.format("%Y-%m-%dT%H:%M:%S").to_string()
}

fn get_pretty_name(
    node: &DisplayNode,
    name_and_padding: String,
    display_data: &DisplayData,
) -> String {
    if display_data.initial.colors_on {
        let meta_result = fs::metadata(&node.name);
        let directory_color = display_data
            .ls_colors
            .style_for_path_with_metadata(&node.name, meta_result.as_ref().ok());
        let ansi_style = directory_color
            .map(Style::to_nu_ansi_term_style)
            .unwrap_or_default();
        let out = ansi_style.paint(name_and_padding);
        format!("{out}")
    } else {
        name_and_padding
    }
}

pub fn get_units(output_str: &str) -> &'static [&'static str; 5] {
    if get_type_of_thousand(output_str) == 1024 {
        &IEC_UNITS
    } else {
        &SI_UNITS
    }
}

// If we are working with SI units or not
pub fn get_type_of_thousand(output_str: &str) -> u64 {
    if output_str.is_empty() {
        1024
    } else if output_str == "si" {
        1000
    } else if output_str.contains('i') || output_str.len() == 1 {
        1024
    } else {
        1000
    }
}

pub fn get_number_format(output_str: &str) -> Option<(u64, &'static str)> {
    if output_str.starts_with('b') {
        return Some((1, "B"));
    }
    let units = get_units(output_str);
    for (i, u) in units.iter().enumerate() {
        if output_str.starts_with(u.chars().next().unwrap().to_ascii_lowercase()) {
            let thousand = get_type_of_thousand(output_str);
            let marker = thousand.pow((units.len() - i) as u32);
            return Some((marker, u));
        }
    }
    None
}

pub fn human_readable_number(size: u64, output_str: &str) -> String {
    if output_str == "count" {
        return size.to_string();
    };
    match get_number_format(output_str) {
        Some((x, u)) => {
            format!("{}{}", (size / x), u)
        }
        None => {
            let units = get_units(output_str);
            let thousand = get_type_of_thousand(output_str);
            for (i, u) in units.iter().enumerate() {
                let marker = thousand.pow((units.len() - i) as u32);
                if size >= marker {
                    if size / marker < 10 {
                        let value = format!("{:.1}", (size as f32 / marker as f32));
                        // {:.1} rounds 9.95 to 9.99 up to "10.0": show that as a
                        // two-digit size like the branch below.
                        if value == "10.0" {
                            return format!("10{u}");
                        }
                        return format!("{value}{u}");
                    } else {
                        return format!("{}{}", (size / marker), u);
                    }
                }
            }
            format!("{size}B")
        }
    }
}

mod tests {
    #[allow(unused_imports)]
    use super::*;
    #[allow(unused_imports)]
    use std::path::PathBuf;

    #[cfg(test)]
    fn get_fake_display_data(longest_string_length: usize) -> DisplayData {
        DisplayData {
            initial: fake_initial(),
            num_chars_needed_on_left_most: 5,
            base_size: 2_u64.pow(12), // 4.0K
            longest_string_length,
            ls_colors: LsColors::from_env().unwrap_or_default(),
        }
    }

    #[cfg(test)]
    fn fake_initial() -> InitialDisplayData {
        InitialDisplayData {
            short_paths: true,
            is_reversed: false,
            colors_on: false,
            dim: false,
            by_filecount: false,
            by_filetime: None,
            is_screen_reader: false,
            output_format: "".into(),
            bars_on_right: false,
            classic: true,
            palette: Palette::plain(),
            scanned_paths: vec![],
        }
    }

    /// Run draw_it on a tree and return what it printed
    #[cfg(test)]
    fn draw_to_string(
        idd: InitialDisplayData,
        root: &DisplayNode,
        no_bars: bool,
        width: usize,
    ) -> String {
        let mut out = Vec::new();
        draw_it(idd, root, no_bars, width, false, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn test_format_str() {
        let n = DisplayNode {
            name: PathBuf::from("/short"),
            size: 2_u64.pow(12), // This is 4.0K
            children: vec![],
        };
        let indent = "┌─┴";
        let percent_bar = "";
        let is_biggest = false;
        let data = get_fake_display_data(20);

        let s = format_string(&n, indent, percent_bar, is_biggest, &data);
        assert_eq!(s, "4.0Ki ┌─┴ short");
    }

    #[test]
    fn test_format_str_long_name() {
        let name = "very_long_name_longer_than_the_eighty_character_limit_very_long_name_this_bit_will_truncate";
        let n = DisplayNode {
            name: PathBuf::from(name),
            size: 2_u64.pow(12), // This is 4.0K
            children: vec![],
        };
        let indent = "┌─┴";
        let percent_bar = "";
        let is_biggest = false;

        let data = get_fake_display_data(64);
        let s = format_string(&n, indent, percent_bar, is_biggest, &data);
        assert_eq!(
            s,
            "4.0Ki ┌─┴ very_long_name_longer_than_the_eighty_character_limit_very_.."
        );
    }

    #[test]
    fn test_format_str_long_name_wide_chars() {
        // Wide (2 column) characters must be truncated by display width, not by
        // char count, otherwise the line overflows the terminal.
        let name = "ラウトは難しいですラウトは難しいですラウトは難しいです";
        let n = DisplayNode {
            name: PathBuf::from(name),
            size: 2_u64.pow(12),
            children: vec![],
        };
        let indent = "┌─┴";
        let percent_bar = "";
        let is_biggest = false;

        // longest_string_length of 20 leaves 20 - 3 = 17 columns for the name,
        // of which 2 are the '..' marker: 7 wide chars (14 cols) then '..'
        let data = get_fake_display_data(20);
        let s = format_string(&n, indent, percent_bar, is_biggest, &data);
        assert_eq!(s, "4.0Ki ┌─┴ ラウトは難しい..");
        assert_eq!(UnicodeWidthStr::width(&*s), 26);
    }

    #[test]
    fn test_format_str_screen_reader() {
        let n = DisplayNode {
            name: PathBuf::from("/short"),
            size: 2_u64.pow(12), // This is 4.0K
            children: vec![],
        };
        let indent = "";
        let percent_bar = "3";
        let is_biggest = false;
        let mut data = get_fake_display_data(20);
        data.initial.is_screen_reader = true;

        let s = format_string(&n, indent, percent_bar, is_biggest, &data);
        assert_eq!(s, "short               3 4.0Ki 100%");
    }

    #[test]
    fn test_machine_readable_filecount() {
        assert_eq!(human_readable_number(1, "count"), "1");
        assert_eq!(human_readable_number(1000, "count"), "1000");
        assert_eq!(human_readable_number(1024, "count"), "1024");
    }

    #[test]
    fn test_human_readable_number() {
        assert_eq!(human_readable_number(1, ""), "1B");
        assert_eq!(human_readable_number(956, ""), "956B");
        assert_eq!(human_readable_number(1004, ""), "1004B");
        assert_eq!(human_readable_number(1024, ""), "1.0Ki");
        assert_eq!(human_readable_number(1536, ""), "1.5Ki");
        assert_eq!(human_readable_number(1024 * 512, ""), "512Ki");
        assert_eq!(human_readable_number(1024 * 1024, ""), "1.0Mi");
        assert_eq!(human_readable_number(1024 * 1024 * 1024 - 1, ""), "1023Mi");
        assert_eq!(human_readable_number(1024 * 1024 * 1024 * 20, ""), "20Gi");
        assert_eq!(
            human_readable_number(1024 * 1024 * 1024 * 1024, ""),
            "1.0Ti"
        );
        assert_eq!(
            human_readable_number(1024 * 1024 * 1024 * 1024 * 234, ""),
            "234Ti"
        );
        assert_eq!(
            human_readable_number(1024 * 1024 * 1024 * 1024 * 1024, ""),
            "1.0Pi"
        );
    }

    #[test]
    fn test_human_readable_number_si() {
        assert_eq!(human_readable_number(1024 * 100, ""), "100Ki");
        assert_eq!(human_readable_number(1024 * 100, "si"), "102K");
        // 9.95Ki to 9.99Ki round up to ten: no decimal place, like 10Ki.
        assert_eq!(human_readable_number(1024 * 10 - 1, ""), "10Ki");
        assert_eq!(human_readable_number(10189, ""), "10Ki");
        assert_eq!(human_readable_number(10188, ""), "9.9Ki");
        assert_eq!(human_readable_number(9999, "si"), "10K");
    }

    // Refer to https://en.wikipedia.org/wiki/Byte#Multiple-byte_units
    #[test]
    fn test_human_readable_number_kb() {
        let hrn = human_readable_number;
        assert_eq!(hrn(1023, "b"), "1023B");
        assert_eq!(hrn(1000 * 1000, "bytes"), "1000000B");
        assert_eq!(hrn(1023, "kb"), "1K");
        assert_eq!(hrn(1023, "k"), "0Ki");
        assert_eq!(hrn(1023, "kib"), "0Ki");
        assert_eq!(hrn(1024, "kib"), "1Ki");
        assert_eq!(hrn(1024 * 512, "kib"), "512Ki");
        assert_eq!(hrn(1024 * 1024, "kib"), "1024Ki");
        assert_eq!(hrn(1024 * 1000 * 1000 * 20, "kib"), "20000000Ki");
        assert_eq!(hrn(1024 * 1024 * 1000 * 20, "mib"), "20000Mi");
        assert_eq!(hrn(1024 * 1024 * 1024 * 20, "gib"), "20Gi");
    }

    #[cfg(test)]
    fn build_draw_data(disp: &DisplayData, size: u32) -> (DrawData<'_>, DisplayNode) {
        let n = DisplayNode {
            name: PathBuf::from("/short"),
            size: 2_u64.pow(size),
            children: vec![],
        };
        let first_size_bar = repeat_n(BLOCKS[0], 13).collect();
        let dd = DrawData {
            indent: "".into(),
            percent_bar: first_size_bar,
            display_data: disp,
        };
        (dd, n)
    }

    #[test]
    fn test_draw_data() {
        let disp = &get_fake_display_data(20);
        let (dd, n) = build_draw_data(disp, 12);
        let bar = dd.generate_bar(&n, 1);
        assert_eq!(bar, "█████████████");
    }

    #[test]
    fn test_draw_data2() {
        let disp = &get_fake_display_data(20);
        let (dd, n) = build_draw_data(disp, 11);
        let bar = dd.generate_bar(&n, 2);
        assert_eq!(bar, "██████░░░░░░░");
    }
    #[test]
    fn test_draw_data3() {
        let mut disp = get_fake_display_data(20);
        let (dd, n) = build_draw_data(&disp, 11);
        let bar = dd.generate_bar(&n, 3);
        assert_eq!(bar, "██████▒▒▒▒▒▒▒");

        disp.initial.bars_on_right = true;
        let (dd, n) = build_draw_data(&disp, 11);
        let bar = dd.generate_bar(&n, 3);
        assert_eq!(bar, "▒▒▒▒▒▒▒██████")
    }
    #[test]
    fn test_draw_data4() {
        let disp = &get_fake_display_data(20);
        let (dd, n) = build_draw_data(disp, 10);
        // After 4 we have no more levels of shading so 4+ is the same
        let bar = dd.generate_bar(&n, 4);
        assert_eq!(bar, "███▓▓▓▓▓▓▓▓▓▓");
        let bar = dd.generate_bar(&n, 5);
        assert_eq!(bar, "███▓▓▓▓▓▓▓▓▓▓");
    }

    #[test]
    fn test_draw_data_empty_entry() {
        // A 0% entry used to get one block: bars were one block too long
        let disp = &get_fake_display_data(20);
        let (dd, mut n) = build_draw_data(disp, 0);
        n.size = 0;
        assert_eq!(dd.generate_bar(&n, 1), "             ");
        assert_eq!(dd.generate_bar(&n, 2), "░░░░░░░░░░░░░");
        let mut disp = get_fake_display_data(20);
        disp.initial.bars_on_right = true;
        let (dd, mut n) = build_draw_data(&disp, 0);
        n.size = 0;
        assert_eq!(dd.generate_bar(&n, 3), "▒▒▒▒▒▒▒▒▒▒▒▒▒");
    }

    #[test]
    fn test_format_str_modern_empty_entry() {
        // A zero size entry gets only the track, no sliver
        let n = DisplayNode {
            name: PathBuf::from("/empty"),
            size: 0,
            children: vec![],
        };
        let data = get_fake_modern_display_data(20);
        let s = format_string(&n, "├──", "██████████", false, &data);
        assert_eq!(s, "   0B ├── empty             ──────────  0.0%");
    }

    #[test]
    fn test_format_percent() {
        assert_eq!(format_percent(0.0), "0.0%");
        assert_eq!(format_percent(4.24), "4.2%");
        assert_eq!(format_percent(9.94), "9.9%");
        // Rounds up to ten: no decimal place
        assert_eq!(format_percent(9.96), "10%");
        assert_eq!(format_percent(42.4), "42%");
        assert_eq!(format_percent(100.0), "100%");
    }

    #[test]
    fn test_bar_cells() {
        assert_eq!(bar_cells(0.0, false, 10), (0, 0, 10));
        // A non empty entry always gets a sliver
        assert_eq!(bar_cells(0.0, true, 10), (0, 1, 9));
        assert_eq!(bar_cells(0.5, true, 10), (5, 0, 5));
        assert_eq!(bar_cells(0.33, true, 10), (3, 2, 6));
        assert_eq!(bar_cells(1.0, true, 10), (10, 0, 0));
        // Out of range and non finite shares are clamped
        assert_eq!(bar_cells(1.5, true, 10), (10, 0, 0));
        assert_eq!(bar_cells(f32::NAN, true, 3), (0, 1, 2));
        assert_eq!(bar_cells(0.5, true, 0), (0, 0, 0));
        for width in 1..20 {
            for i in 0..=100 {
                let (full, partial, track) = bar_cells(i as f32 / 100.0, true, width);
                assert_eq!(full + usize::from(partial > 0) + track, width);
            }
        }
    }

    #[test]
    fn test_modern_bar() {
        let p = Palette::plain();
        assert_eq!(draw_modern_bar(0.5, true, 6, false, &p), "███───");
        assert_eq!(draw_modern_bar(0.5, true, 6, true, &p), "───███");
        assert_eq!(draw_modern_bar(0.25, true, 3, false, &p), "▊──");
        assert_eq!(draw_modern_bar(0.0, false, 3, false, &p), "───");
    }

    #[cfg(test)]
    fn get_fake_modern_display_data(longest_string_length: usize) -> DisplayData {
        let mut data = get_fake_display_data(longest_string_length);
        data.initial.classic = false;
        data.base_size = 2_u64.pow(13);
        data
    }

    #[test]
    fn test_format_str_modern() {
        let n = DisplayNode {
            name: PathBuf::from("/short"),
            size: 2_u64.pow(12), // 4.0K, half of the base size
            children: vec![],
        };
        let data = get_fake_modern_display_data(20);
        let s = format_string(&n, "╭─┴", "██████████", false, &data);
        assert_eq!(s, "4.0Ki ╭─┴ short             █████─────   50%");

        // No bars: no padding and no percent
        let s = format_string(&n, "╭─┴", "", false, &data);
        assert_eq!(s, "4.0Ki ╭─┴ short");
    }

    #[test]
    fn test_format_str_modern_wide_chars() {
        let n = DisplayNode {
            name: PathBuf::from("ラウト"),
            size: 2_u64.pow(9),
            children: vec![],
        };
        let data = get_fake_modern_display_data(20);
        let s = format_string(&n, "├──", "████", false, &data);
        assert_eq!(s, " 512B ├── ラウト            ▎───  6.2%");
        // size(5) + 1 + 20 + 2 + bar(4) + 1 + percent(5)
        assert_eq!(UnicodeWidthStr::width(&*s), 38);

        let name = "ラウトは難しいですラウトは難しいですラウトは難しいです";
        let n = DisplayNode {
            name: PathBuf::from(name),
            size: 2_u64.pow(12),
            children: vec![],
        };
        let s = format_string(&n, "╭─┴", "", false, &data);
        assert_eq!(s, "4.0Ki ╭─┴ ラウトは難しい..");
    }

    #[test]
    fn test_modern_size_colors() {
        let n = DisplayNode {
            name: PathBuf::from("/short"),
            size: 2_u64.pow(12),
            children: vec![],
        };
        let mut data = get_fake_modern_display_data(20);
        data.initial.palette = Palette {
            level: crate::theme::ColorLevel::Basic,
            theme: crate::cli::Theme::Default,
            dim: false,
        };
        assert_eq!(
            get_modern_size(&n, true, &data),
            "\u{1b}[1m4.0\u{1b}[0m\u{1b}[2mKi\u{1b}[0m"
        );
        assert_eq!(get_modern_size(&n, false, &data), "4.0\u{1b}[2mKi\u{1b}[0m");
    }

    #[test]
    fn test_header_line() {
        let n = DisplayNode {
            name: PathBuf::from("/short"),
            size: 2_u64.pow(12),
            children: vec![],
        };
        let mut data = get_fake_modern_display_data(20);
        data.initial.scanned_paths = vec!["/some/dir".into()];
        assert_eq!(header_line(&n, &data, 80), "path /some/dir  total 4.0Ki");

        data.initial.scanned_paths = vec!["ラウトは難しいです".into(), "b".into()];
        // 'paths ' + 2 spaces + 'total 4.0Ki' leaves 3 columns: one wide char and '…'
        let s = header_line(&n, &data, 6 + 3 + 2 + 11);
        assert_eq!(s, "paths ラ…  total 4.0Ki");
        assert!(UnicodeWidthStr::width(&*s) <= 22);

        // Too narrow for any path: only the total
        assert_eq!(header_line(&n, &data, 15), "total 4.0Ki");
        assert_eq!(header_line(&n, &data, 2), "total 4.0Ki");
    }

    #[test]
    fn test_get_pretty_file_modified_time() {
        // Create a timestamp for 2023-07-12 00:00:00 in local time
        let local_dt = Local.with_ymd_and_hms(2023, 7, 12, 0, 0, 0).unwrap();
        let timestamp = local_dt.timestamp();

        // Format expected output
        let expected_output = local_dt.format("%Y-%m-%dT%H:%M:%S").to_string();

        assert_eq!(get_pretty_file_modified_time(timestamp), expected_output);

        // Test another timestamp
        let local_dt = Local.with_ymd_and_hms(2020, 1, 1, 12, 0, 0).unwrap();
        let timestamp = local_dt.timestamp();
        let expected_output = local_dt.format("%Y-%m-%dT%H:%M:%S").to_string();

        assert_eq!(get_pretty_file_modified_time(timestamp), expected_output);

        // Test timestamp for epoch start (1970-01-01T00:00:00)
        let local_dt = Local.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap();
        let timestamp = local_dt.timestamp();
        let expected_output = local_dt.format("%Y-%m-%dT%H:%M:%S").to_string();

        assert_eq!(get_pretty_file_modified_time(timestamp), expected_output);

        // Test a future timestamp
        let local_dt = Local.with_ymd_and_hms(2030, 12, 25, 6, 30, 0).unwrap();
        let timestamp = local_dt.timestamp();
        let expected_output = local_dt.format("%Y-%m-%dT%H:%M:%S").to_string();

        assert_eq!(get_pretty_file_modified_time(timestamp), expected_output);
    }

    #[test]
    fn test_filetime_after_year_9999() {
        // Years after 9999 print as '+11476-08-15T..', wider than 19 columns:
        // this used to panic with 'capacity overflow'
        let future = 300_000_000_000;
        let root = DisplayNode {
            name: PathBuf::from("fut"),
            size: future,
            children: vec![
                DisplayNode {
                    name: PathBuf::from("fut/a"),
                    size: future,
                    children: vec![],
                },
                DisplayNode {
                    name: PathBuf::from("fut/b"),
                    size: 0,
                    children: vec![],
                },
            ],
        };
        let wide = get_pretty_file_modified_time(future as i64);
        let narrow = get_pretty_file_modified_time(0);
        assert!(wide.chars().count() > FILETIME_SHOW_LENGTH);
        for classic in [true, false] {
            let mut idd = fake_initial();
            idd.classic = classic;
            idd.by_filetime = Some(FileTime::Modified);
            let s = draw_to_string(idd, &root, false, 80);
            assert!(s.contains(&wide), "{s}");
            // The narrower date is padded to line up with the wide ones
            let pad = " ".repeat(wide.chars().count() - narrow.chars().count());
            assert!(s.contains(&format!("{pad}{narrow} ")), "{s}");
        }
    }

    #[cfg(test)]
    fn deep_tree(levels: usize) -> DisplayNode {
        let mut path = PathBuf::from("deep");
        let mut paths = vec![path.clone()];
        for i in 1..=levels {
            path = path.join(format!("d{i}"));
            paths.push(path.clone());
        }
        let mut node = DisplayNode {
            name: path.join("file"),
            size: 5000,
            children: vec![],
        };
        for p in paths.into_iter().rev() {
            node = DisplayNode {
                name: p,
                size: 5000,
                children: vec![node],
            };
        }
        node
    }

    #[cfg(test)]
    fn small_tree() -> DisplayNode {
        let child = |name: &str, size| DisplayNode {
            name: PathBuf::from(name),
            size,
            children: vec![],
        };
        DisplayNode {
            name: PathBuf::from("somedir"),
            size: 3000,
            children: vec![
                DisplayNode {
                    name: PathBuf::from("somedir/a_rather_long_directory_name"),
                    size: 2000,
                    children: vec![child("somedir/a_rather_long_directory_name/f", 2000)],
                },
                child("somedir/ラウトは難しいです", 1000),
                child("somedir/empty", 0),
            ],
        }
    }

    #[test]
    fn test_narrow_terminals_do_not_panic() {
        // Used to panic with 'Terminal width not wide enough to draw
        // directory tree' or 'Not enough terminal width'
        for (tree, shallow) in [(small_tree(), true), (deep_tree(40), false)] {
            for classic in [true, false] {
                for filetime in [false, true] {
                    for no_bars in [false, true] {
                        for width in 1..=40 {
                            let mut idd = fake_initial();
                            idd.classic = classic;
                            if filetime {
                                idd.by_filetime = Some(FileTime::Modified);
                            }
                            let s = draw_to_string(idd, &tree, no_bars, width);
                            assert!(s.lines().count() >= tree_len(&tree));
                            // Lines fit once the tree and the size column do
                            if shallow && !filetime && width >= 20 {
                                for line in s.lines() {
                                    assert!(
                                        UnicodeWidthStr::width(line) <= width,
                                        "{width}: {line:?}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn tree_len(node: &DisplayNode) -> usize {
        1 + node.children.iter().map(tree_len).sum::<usize>()
    }

    #[test]
    fn test_trim_to_width() {
        assert_eq!(trim_to_width("abc".into(), 3), "abc");
        assert_eq!(trim_to_width("abcd".into(), 3), "a..");
        assert_eq!(trim_to_width("abcd".into(), 2), "..");
        assert_eq!(trim_to_width("abcd".into(), 1), "…");
        assert_eq!(trim_to_width("abcd".into(), 0), "…");
        assert_eq!(trim_to_width("ラウト".into(), 5), "ラ..");
    }
}
