//! Release markers shared by the reference plugins. Offsets point to the
//! separator before the marker, so callers can safely slice the original UTF-8.
use nom::{
    IResult, Parser,
    branch::alt,
    bytes::complete::{tag, take_while_m_n},
    character::complete::one_of,
    combinator::{opt, recognize},
    multi::many0_count,
};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

fn digits<'a>(min: usize, max: usize) -> impl FnMut(&'a str) -> IResult<&'a str, &'a str> {
    take_while_m_n(min, max, |c: char| {
        c.is_ascii_digit()
            || (!c.is_ascii() && c.general_category() == GeneralCategory::DecimalNumber)
    })
}

fn boundary(c: char, extra: &str) -> bool {
    c.is_whitespace() || matches!(c, '.' | '_') || extra.contains(c)
}

fn starts<'a>(s: &'a str, extra: &'static str) -> impl Iterator<Item = (usize, &'a str)> {
    std::iter::once((0, s)).chain(
        s.char_indices()
            .filter(move |(_, c)| boundary(*c, extra))
            .map(move |(i, c)| (i, &s[i + c.len_utf8()..])),
    )
}

/// First complete, delimited episode or date marker.
pub fn find<'a, T>(s: &'a str, parser: fn(&'a str) -> IResult<&'a str, T>) -> Option<(usize, T)> {
    starts(s, "-").find_map(|(i, t)| {
        let (rest, value) = parser(t).ok()?;
        rest.chars()
            .next()
            .is_none_or(|c| boundary(c, "-"))
            .then_some((i, value))
    })
}

/// Single S01E02 marker. Long s is the Unicode case-fold equivalent of S.
pub fn episode(s: &str) -> IResult<&str, (&str, &str)> {
    let (r, (_, season, _, episode)) =
        (one_of("Ssſ"), digits(1, 2), one_of("Ee"), digits(1, 3)).parse(s)?;
    Ok((r, (season, episode)))
}

/// S01E02, optionally followed by more episodes. Return the first episode.
pub fn episodes(s: &str) -> IResult<&str, (&str, &str)> {
    let (r, pair) = episode(s)?;
    let (r, _) = many0_count((opt(one_of("+-")), one_of("Ee"), digits(1, 3))).parse(r)?;
    Ok((r, pair))
}

/// Alternate 1x02 format.
pub fn cross_episode(s: &str) -> IResult<&str, (&str, &str)> {
    let (r, (season, _, episode)) = (digits(1, 2), one_of("xX"), digits(2, 3)).parse(s)?;
    Ok((r, (season, episode)))
}

fn year(s: &str) -> IResult<&str, &str> {
    recognize((alt((tag("19"), tag("20"))), digits(2, 2))).parse(s)
}

/// Daily release date, preserving the original decimal digits.
pub fn date(s: &str) -> IResult<&str, (&str, &str, &str)> {
    let (r, (y, _, m, _, d)) =
        (year, one_of(".-"), digits(2, 2), one_of(".-"), digits(2, 2)).parse(s)?;
    Ok((r, (y, m, d)))
}

/// Last valid, non-overlapping movie year, including bracketed years.
pub fn movie_year(s: &str) -> Option<(usize, i64)> {
    let mut next = 0;
    let mut result = None;
    for (i, t) in starts(s, "([") {
        if i < next {
            continue;
        }
        let Ok((rest, y)) = year(t) else { continue };
        let end = rest.chars().next();
        if end.is_some_and(|c| !boundary(c, ")]")) {
            continue;
        }
        next = s.len() - rest.len() + end.map_or(0, char::len_utf8);
        if let Ok(n) = y.parse() {
            result = Some((i, n));
        }
    }
    result
}

/// First complete quality token. Match ASCII labels without allocating.
pub fn token<'a>(s: &str, words: &[&'a str]) -> Option<(usize, &'a str)> {
    starts(s, "-[").find_map(|(i, t)| {
        words.iter().find_map(|&word| {
            let head = t.get(..word.len())?;
            let tail = &t[word.len()..];
            (head.eq_ignore_ascii_case(word)
                && tail.chars().next().is_none_or(|c| boundary(c, "-]")))
            .then_some((i, word))
        })
    })
}

/// Trailing group, allowing an optional file extension.
pub fn release_group(s: &str) -> Option<String> {
    let (_, tail) = s.rsplit_once('-')?;
    let group = if let Some((g, ext)) = tail.split_once('.') {
        if !(2..=4).contains(&ext.len()) || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        g
    } else {
        tail
    };
    if !(2..=20).contains(&group.len())
        || !group.bytes().all(|b| b.is_ascii_alphanumeric())
        || ["dl", "x264", "x265", "h264", "h265"]
            .iter()
            .any(|x| group.eq_ignore_ascii_case(x))
    {
        return None;
    }
    Some(group.to_owned())
}
