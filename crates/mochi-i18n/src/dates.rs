//! Short month/day formats matching the legacy frontend's Intl formatter.
//! Calendar arithmetic stays in the caller; these are display templates.

pub fn day_month(lang: &str, month: u32, day: u32) -> String {
    let months = match lang {
        "zh-Hans" => return format!("{month}月{day}日"),
        "hi" => [
            "जन॰",
            "फ़र॰",
            "मार्च",
            "अप्रैल",
            "मई",
            "जून",
            "जुल॰",
            "अग॰",
            "सित॰",
            "अक्टू॰",
            "नव॰",
            "दिस॰",
        ],
        "es" => [
            "ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sept", "oct", "nov", "dic",
        ],
        "ar" => [
            "يناير",
            "فبراير",
            "مارس",
            "أبريل",
            "مايو",
            "يونيو",
            "يوليو",
            "أغسطس",
            "سبتمبر",
            "أكتوبر",
            "نوفمبر",
            "ديسمبر",
        ],
        "fr" => [
            "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.",
            "nov.", "déc.",
        ],
        "bn" => [
            "জানু",
            "ফেব",
            "মার্চ",
            "এপ্রি",
            "মে",
            "জুন",
            "জুল",
            "আগ",
            "সেপ",
            "অক্টো",
            "নভে",
            "ডিসে",
        ],
        "pt-BR" => [
            "jan.", "fev.", "mar.", "abr.", "mai.", "jun.", "jul.", "ago.", "set.", "out.", "nov.",
            "dez.",
        ],
        "ru" => [
            "янв.",
            "февр.",
            "мар.",
            "апр.",
            "мая",
            "июн.",
            "июл.",
            "авг.",
            "сент.",
            "окт.",
            "нояб.",
            "дек.",
        ],
        "id" => [
            "Jan", "Feb", "Mar", "Apr", "Mei", "Jun", "Jul", "Agu", "Sep", "Okt", "Nov", "Des",
        ],
        _ => [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ],
    };
    let Some(name) = month.checked_sub(1).and_then(|n| months.get(n as usize)) else {
        return day.to_string();
    };
    match lang {
        "en" => format!("{name} {day}"),
        "pt-BR" => format!("{day} de {name}"),
        "bn" => {
            let digits: String = day
                .to_string()
                .bytes()
                .map(|d| char::from_u32('০' as u32 + u32::from(d - b'0')).unwrap_or('?'))
                .collect();
            format!("{digits} {name}")
        }
        "hi" | "es" | "ar" | "fr" | "ru" | "id" => format!("{day} {name}"),
        _ => format!("{name} {day}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_match_the_interface_month_order_and_digits() {
        assert_eq!(day_month("en", 9, 28), "Sep 28");
        assert_eq!(day_month("fr", 9, 28), "28 sept.");
        assert_eq!(day_month("zh-Hans", 9, 28), "9月28日");
        assert_eq!(day_month("bn", 9, 28), "২৮ সেপ");
        assert_eq!(day_month("pt-BR", 9, 28), "28 de set.");
    }
}
