//! 牌面与牌堆。
//!
//! 牌的文本形式是**解析与输出的唯一约定**：`rank symbol + suit symbol`，例如
//! `As`（黑桃 A）、`Td`（方块 10）、`7h`（红桃 7）。解析接受小写花色、`T` 或
//! `10` 两种十点写法；输出永远是规范形式，因此"同一张牌"在 JSON、提示词与测试
//! 断言里是同一个字符串。
//!
//! 牌堆的顺序只有一种约定：`draw` 从**末尾**取牌，[`Deck::from_draw_order`]
//! 因此把入参解释成"第一张抽出的牌排在最前"。引擎的脚本化牌序依赖这条约定。
//!
//! 洗牌不依赖具体随机源：[`Deck::shuffle`] 接受一个返回 `[0, bound)` 的闭包，
//! 生产路径传 `rand`，测试传确定序列。这样 `cards.rs` 的用例不碰全局随机状态。

use std::fmt;

use rand::RngExt as _;

/// 花色。
///
/// `Ord` 的顺序只用于稳定输出（整副牌的枚举顺序），不参与牌力比较——同花比较
/// 只看点数。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Suit {
    Clubs,
    Diamonds,
    Hearts,
    Spades,
}

impl Suit {
    /// 全部花色，按 [`Ord`] 顺序。
    pub const ALL: [Self; 4] = [Self::Clubs, Self::Diamonds, Self::Hearts, Self::Spades];

    /// 一字符符号：`c` / `d` / `h` / `s`。
    #[must_use]
    pub fn symbol(self) -> char {
        match self {
            Self::Clubs => 'c',
            Self::Diamonds => 'd',
            Self::Hearts => 'h',
            Self::Spades => 's',
        }
    }

    /// 由一字符符号解析，大小写都接受。
    #[must_use]
    pub fn from_symbol(symbol: char) -> Option<Self> {
        match symbol.to_ascii_lowercase() {
            'c' => Some(Self::Clubs),
            'd' => Some(Self::Diamonds),
            'h' => Some(Self::Hearts),
            's' => Some(Self::Spades),
            _ => None,
        }
    }
}

/// 一张牌：点数 2-14（11 = J，12 = Q，13 = K，14 = A）加花色。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Card {
    rank: u8,
    suit: Suit,
}

impl Card {
    /// 最小点数：2。
    pub const MIN_RANK: u8 = 2;
    /// 最大点数：A。
    pub const MAX_RANK: u8 = 14;

    /// 由点数与花色造一张牌。点数超出 `2..=14` 时返回 `None`。
    #[must_use]
    pub fn new(rank: u8, suit: Suit) -> Option<Self> {
        if (Self::MIN_RANK..=Self::MAX_RANK).contains(&rank) {
            Some(Self { rank, suit })
        } else {
            None
        }
    }

    /// 点数：2-10、11（J）、12（Q）、13（K）、14（A）。
    #[must_use]
    pub fn rank(self) -> u8 {
        self.rank
    }

    /// 花色。
    #[must_use]
    pub fn suit(self) -> Suit {
        self.suit
    }

    /// 解析文本形式。
    ///
    /// 先去掉首尾空白，剩余字符必须恰好是点数加花色；多余的字符一律拒绝，
    /// 因此 `"10dd"` 与 `"Asd"` 都不会被当成合法牌。
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let chars: Vec<char> = text.chars().collect();
        let (rank, suit) = match chars.as_slice() {
            [rank_char, suit_char] => (rank_from_char(*rank_char)?, *suit_char),
            ['1', '0', suit_char] => (10, *suit_char),
            _ => return None,
        };
        Self::new(rank, Suit::from_symbol(suit)?)
    }

    /// 规范文本形式，与 [`Card::parse`] 互逆。
    #[must_use]
    pub fn code(self) -> String {
        format!("{}{}", rank_text(self.rank), self.suit.symbol())
    }
}

impl fmt::Display for Card {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.code())
    }
}

/// 点数的文本形式。
#[must_use]
pub fn rank_text(rank: u8) -> &'static str {
    match rank {
        2 => "2",
        3 => "3",
        4 => "4",
        5 => "5",
        6 => "6",
        7 => "7",
        8 => "8",
        9 => "9",
        10 => "T",
        11 => "J",
        12 => "Q",
        13 => "K",
        14 => "A",
        _ => "?",
    }
}

fn rank_from_char(symbol: char) -> Option<u8> {
    match symbol.to_ascii_uppercase() {
        '2'..='9' => symbol
            .to_digit(10)
            .and_then(|value| u8::try_from(value).ok()),
        'T' => Some(10),
        'J' => Some(11),
        'Q' => Some(12),
        'K' => Some(13),
        'A' => Some(14),
        _ => None,
    }
}

/// 一副牌。
///
/// 内部顺序是"栈"：末尾是下一张要抽出的牌。整副 52 张之外的用途（脚本化牌序、
/// 诊断）通过 [`Deck::from_draw_order`] 构造，它不校验唯一性——脚本化牌序的
/// 合法性由调用方保证。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deck {
    cards: Vec<Card>,
}

impl Deck {
    /// 完整的一副 52 张牌，未洗。顺序是花色优先、点数升序。
    #[must_use]
    pub fn full() -> Self {
        let mut cards = Vec::with_capacity(52);
        for suit in Suit::ALL {
            for rank in Card::MIN_RANK..=Card::MAX_RANK {
                if let Some(card) = Card::new(rank, suit) {
                    cards.push(card);
                }
            }
        }
        Self { cards }
    }

    /// 由"抽牌顺序"构造：入参第一张就是第一次 [`Deck::draw`] 返回的牌。
    #[must_use]
    pub fn from_draw_order(cards: Vec<Card>) -> Self {
        let mut cards = cards;
        cards.reverse();
        Self { cards }
    }

    /// 剩余张数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.cards.len()
    }

    /// 是否已经抽空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cards.is_empty()
    }

    /// 抽一张牌。抽空后返回 `None`。
    pub fn draw(&mut self) -> Option<Card> {
        self.cards.pop()
    }

    /// 连续抽 `count` 张牌。剩余不足时返回实际抽到的张数，抽空即止。
    pub fn draw_n(&mut self, count: usize) -> Vec<Card> {
        (0..count).filter_map(|_| self.draw()).collect()
    }

    /// 剩余牌，按抽牌顺序排列（下一张在最前）。
    #[must_use]
    pub fn remaining(&self) -> Vec<Card> {
        self.cards.iter().rev().copied().collect()
    }

    /// 洗牌。
    ///
    /// `random(bound)` 必须返回 `[0, bound)` 内的整数；返回值超出范围时按取模
    /// 处理，保证不会 panic——洗牌不需要一个会崩的失败路径。
    pub fn shuffle(&mut self, mut random: impl FnMut(usize) -> usize) {
        for index in (1..self.cards.len()).rev() {
            let bound = index + 1;
            let swap_with = random(bound) % bound;
            self.cards.swap(index, swap_with);
        }
    }

    /// 完整的一副牌洗好。
    #[must_use]
    pub fn shuffled() -> Self {
        let mut rng = rand::rng();
        let mut deck = Self::full();
        deck.shuffle(|bound| rng.random_range(0..bound));
        deck
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_card_round_trips_through_its_code() {
        let mut seen = 0;
        for suit in Suit::ALL {
            for rank in Card::MIN_RANK..=Card::MAX_RANK {
                let card = Card::new(rank, suit).unwrap();
                assert_eq!(Card::parse(&card.code()), Some(card));
                seen += 1;
            }
        }
        assert_eq!(seen, 52);
    }

    #[test]
    fn ten_can_be_written_as_t_or_10() {
        let ten_of_hearts = Card::new(10, Suit::Hearts).unwrap();
        assert_eq!(Card::parse("Th"), Some(ten_of_hearts));
        assert_eq!(Card::parse("10h"), Some(ten_of_hearts));
        assert_eq!(ten_of_hearts.code(), "Th");
    }

    #[test]
    fn parsing_is_case_insensitive_but_else_strict() {
        let ace_of_spades = Card::new(14, Suit::Spades).unwrap();
        assert_eq!(Card::parse("as"), Some(ace_of_spades));
        assert_eq!(Card::parse(" AS "), Some(ace_of_spades));
        for bad in ["", "A", "Asd", "1s", "11s", "0s", "Zz", "xs", "10", "A♠"] {
            assert_eq!(Card::parse(bad), None, "{bad:?} 不该被解析成牌");
        }
    }

    #[test]
    fn ranks_outside_the_deck_are_rejected() {
        for rank in [0, 1, 15, 255] {
            assert_eq!(Card::new(rank, Suit::Spades), None);
        }
        assert_eq!(Card::new(2, Suit::Spades).map(Card::rank), Some(2));
        assert_eq!(Card::new(14, Suit::Spades).map(Card::rank), Some(14));
    }

    #[test]
    fn a_full_deck_has_52_distinct_cards() {
        let deck = Deck::full();
        assert_eq!(deck.len(), 52);
        assert!(!deck.is_empty(), "不应为空");
        let mut cards = deck.remaining();
        cards.sort_by_key(|card| (card.suit(), card.rank()));
        cards.dedup();
        assert_eq!(cards.len(), 52, "整副牌不允许重复");
    }

    #[test]
    fn a_shuffle_with_a_fixed_swap_sequence_reorders_the_deck() {
        let mut deck = Deck::full();
        let before = deck.remaining();
        // 每次交换都把当前末尾换到 0 号位置：52 张牌的顺序必然改变。
        deck.shuffle(|_bound| 0);
        assert_ne!(deck.remaining(), before, "洗牌必须真的改变顺序");
        assert_eq!(deck.len(), 52);
    }

    #[test]
    fn drawing_takes_cards_off_the_top_of_the_remaining_order() {
        let first = Card::parse("As").unwrap();
        let second = Card::parse("Kd").unwrap();
        let third = Card::parse("7h").unwrap();
        let mut deck = Deck::from_draw_order(vec![first, second, third]);
        assert_eq!(deck.remaining(), vec![first, second, third]);
        assert_eq!(deck.draw(), Some(first));
        assert_eq!(deck.remaining(), vec![second, third]);
        assert_eq!(deck.draw_n(2), vec![second, third]);
        assert_eq!(deck.draw(), None);
        assert!(deck.is_empty(), "应当为空");
    }

    #[test]
    fn drawing_more_than_is_left_stops_at_the_end() {
        let mut deck = Deck::from_draw_order(vec![Card::parse("As").unwrap()]);
        assert_eq!(deck.draw_n(5).len(), 1);
        assert_eq!(deck.draw_n(5).len(), 0);
    }

    #[test]
    fn a_shuffle_with_identity_randomness_keeps_every_card() {
        let mut deck = Deck::full();
        let before = deck.remaining();
        // 恒等随机源：每次交换都与自身交换，顺序不变。
        deck.shuffle(|bound| bound - 1);
        assert_eq!(deck.remaining(), before);
    }

    #[test]
    fn a_shuffle_permutes_instead_of_losing_cards() {
        let mut deck = Deck::full();
        deck.shuffle(|bound| bound / 2);
        assert_eq!(deck.len(), 52);
        let mut cards = deck.remaining();
        cards.sort_by_key(|card| (card.suit(), card.rank()));
        cards.dedup();
        assert_eq!(cards.len(), 52, "洗牌只换位置，不能丢牌或造牌");
    }

    #[test]
    fn out_of_range_randomness_is_wrapped_instead_of_panicking() {
        let mut deck = Deck::full();
        // 返回等于 bound 的值：取模后落在范围内，不 panic。
        deck.shuffle(|bound| bound);
        assert_eq!(deck.len(), 52);
    }
}
