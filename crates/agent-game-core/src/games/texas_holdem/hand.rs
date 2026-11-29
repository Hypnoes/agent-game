//! 牌型评级：5 张牌定强弱，7 张牌取最强 5 张。
//!
//! [`HandRank`] 的顺序就是牌力顺序：先比牌型，再按 [`HandRank::ranks`] 的
//! 固定优先级逐位比踢脚。踢脚不足 5 个时补 `0`，因此"一对 A 带 K Q J"与
//! "一对 A 带 K Q T"由同一位上的差值分出胜负。
//!
//! 7 张牌的实现是**枚举 21 种 5 张组合取最大值**，不是分组指针算法。这个规模
//! 下枚举的常数代价小于一次上下文切换，且不会出现"踢脚选错"这一类只有构造
//! 特定牌型才暴露的 bug。

use super::cards::{Card, rank_text};

/// 九种牌型，声明顺序即强弱顺序。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HandCategory {
    HighCard,
    Pair,
    TwoPair,
    ThreeOfAKind,
    Straight,
    Flush,
    FullHouse,
    FourOfAKind,
    StraightFlush,
}

impl HandCategory {
    /// 中文名，用于结算描述。
    #[must_use]
    pub fn chinese(self) -> &'static str {
        match self {
            Self::HighCard => "高牌",
            Self::Pair => "一对",
            Self::TwoPair => "两对",
            Self::ThreeOfAKind => "三条",
            Self::Straight => "顺子",
            Self::Flush => "同花",
            Self::FullHouse => "葫芦",
            Self::FourOfAKind => "四条",
            Self::StraightFlush => "同花顺",
        }
    }
}

/// 一手牌的强度。
///
/// 派生 `Ord` 依赖字段顺序：先比 `category`，再按 `ranks` 逐位比较。`ranks` 的
/// 含义随牌型变化：对子是（对子点数，踢脚 1-3）；两对是（大对，小对，踢脚）；
/// 顺子与同花顺是（顺子最高点）；同花与高牌是全部 5 个点数。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HandRank {
    category: HandCategory,
    ranks: [u8; 5],
}

impl HandRank {
    /// 牌型。
    #[must_use]
    pub fn category(self) -> HandCategory {
        self.category
    }

    /// 用于比较的踢脚序列，短于 5 个时补 `0`。
    #[must_use]
    pub fn ranks(self) -> [u8; 5] {
        self.ranks
    }

    /// 人类可读的牌型描述，例如"葫芦 K 带 7"。
    #[must_use]
    pub fn label(self) -> String {
        let ranks = self.ranks;
        let name = self.category.chinese();
        match self.category {
            HandCategory::HighCard => format!("{name} {}", rank_text(ranks[0])),
            HandCategory::Pair => format!("{name} {}", rank_text(ranks[0])),
            HandCategory::TwoPair => {
                format!("{name} {} 和 {}", rank_text(ranks[0]), rank_text(ranks[1]))
            }
            HandCategory::ThreeOfAKind => format!("{name} {}", rank_text(ranks[0])),
            HandCategory::Straight => format!("{name}（{} 高）", rank_text(ranks[0])),
            HandCategory::Flush => format!("{name}（{} 高）", rank_text(ranks[0])),
            HandCategory::FullHouse => {
                format!("{name} {} 带 {}", rank_text(ranks[0]), rank_text(ranks[1]))
            }
            HandCategory::FourOfAKind => format!("{name} {}", rank_text(ranks[0])),
            HandCategory::StraightFlush => format!("{name}（{} 高）", rank_text(ranks[0])),
        }
    }

    fn new(category: HandCategory, ranks: &[u8]) -> Self {
        let mut padded = [0_u8; 5];
        for (slot, rank) in padded.iter_mut().zip(ranks.iter().copied()) {
            *slot = rank;
        }
        Self {
            category,
            ranks: padded,
        }
    }
}

/// 5 张牌的评级。
///
/// 入参必须是 5 张互不相同的牌（整副牌里同一点数与花色只有一张，引擎的发牌
/// 路径保证了这一点）。重复的牌不会 panic，但结果没有牌理意义。
#[must_use]
pub fn evaluate_five(cards: &[Card; 5]) -> HandRank {
    let flush = cards.iter().all(|card| card.suit() == cards[0].suit());

    let mut ranks: Vec<u8> = cards.iter().map(|card| card.rank()).collect();
    ranks.sort_unstable_by(|left, right| right.cmp(left));

    let mut distinct: Vec<u8> = ranks.clone();
    distinct.dedup();
    let straight_high = straight_high(&distinct);

    // 分组按（数量降序，点数降序）排列，后面的牌型判断直接读这个形状。
    let mut groups: Vec<(u8, u8)> = Vec::new();
    for rank in &ranks {
        match groups.last_mut() {
            Some((count, value)) if value == rank => *count += 1,
            _ => groups.push((1, *rank)),
        }
    }
    groups.sort_by(|left, right| right.0.cmp(&left.0).then(right.1.cmp(&left.1)));

    let shape: Vec<u8> = groups.iter().map(|(count, _)| *count).collect();
    let values: Vec<u8> = groups.iter().map(|(_, value)| *value).collect();

    if flush && let Some(high) = straight_high {
        return HandRank::new(HandCategory::StraightFlush, &[high]);
    }
    match shape.as_slice() {
        [4, 1] => {
            return HandRank::new(HandCategory::FourOfAKind, &[values[0], values[1]]);
        }
        [3, 2] => {
            return HandRank::new(HandCategory::FullHouse, &[values[0], values[1]]);
        }
        _ => {}
    }
    if flush {
        return HandRank::new(HandCategory::Flush, &ranks);
    }
    if let Some(high) = straight_high {
        return HandRank::new(HandCategory::Straight, &[high]);
    }
    match shape.as_slice() {
        [3, 1, 1] => HandRank::new(HandCategory::ThreeOfAKind, &values),
        [2, 2, 1] => HandRank::new(HandCategory::TwoPair, &values),
        [2, 1, 1, 1] => HandRank::new(HandCategory::Pair, &values),
        _ => HandRank::new(HandCategory::HighCard, &ranks),
    }
}

/// 从任意张牌里取最强 5 张。
///
/// 少于 5 张牌时返回 `None`。牌数多于 7 张时复杂度按组合数增长，引擎只会传
/// 2 张底牌加 5 张公共牌；这个函数不为此设上限，因为牌数上限是引擎的约束，
/// 不是牌型的约束。
#[must_use]
pub fn evaluate_best(cards: &[Card]) -> Option<HandRank> {
    if cards.len() < 5 {
        return None;
    }
    let mut best: Option<HandRank> = None;
    for first in 0..cards.len() {
        for second in (first + 1)..cards.len() {
            for third in (second + 1)..cards.len() {
                for fourth in (third + 1)..cards.len() {
                    for fifth in (fourth + 1)..cards.len() {
                        let hand = [
                            cards[first],
                            cards[second],
                            cards[third],
                            cards[fourth],
                            cards[fifth],
                        ];
                        let rank = evaluate_five(&hand);
                        best = Some(best.map_or(rank, |current| current.max(rank)));
                    }
                }
            }
        }
    }
    best
}

/// 顺子最高点。`descending` 必须是从高到低排好的去重点数。
///
/// A-2-3-4-5 的轮子顺子返回 5（不是 14）：它是最小的顺子，输给 6 高顺子。
fn straight_high(descending: &[u8]) -> Option<u8> {
    if descending.len() < 5 {
        return None;
    }
    let wheel = descending.starts_with(&[14, 5, 4, 3, 2]);
    if wheel {
        return Some(5);
    }
    let window = &descending[..5];
    if window[0] - window[4] == 4 {
        Some(window[0])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::games::texas_holdem::cards::rank_text;
    use HandCategory::{
        Flush, FourOfAKind, FullHouse, HighCard, Pair, Straight, StraightFlush, ThreeOfAKind,
        TwoPair,
    };

    fn hand(texts: [&str; 5]) -> HandRank {
        let cards = texts.map(|text| Card::parse(text).unwrap());
        evaluate_five(&cards)
    }

    fn best(texts: &[&str]) -> HandRank {
        let cards: Vec<Card> = texts
            .iter()
            .map(|text| Card::parse(text).unwrap())
            .collect();
        evaluate_best(&cards).unwrap()
    }

    #[test]
    fn every_category_is_recognized() {
        let cases = [
            (["As", "Kd", "9h", "5c", "2s"], HighCard),
            (["As", "Ad", "9h", "5c", "2s"], Pair),
            (["As", "Ad", "9h", "9c", "2s"], TwoPair),
            (["As", "Ad", "Ah", "5c", "2s"], ThreeOfAKind),
            (["As", "2d", "3h", "4c", "5s"], Straight),
            (["As", "Ks", "9s", "5s", "2s"], Flush),
            (["As", "Ad", "Ah", "5c", "5s"], FullHouse),
            (["As", "Ad", "Ah", "Ac", "5s"], FourOfAKind),
            (["As", "Ks", "Qs", "Js", "Ts"], StraightFlush),
        ];
        for (texts, expected) in cases {
            assert_eq!(hand(texts).category(), expected, "{texts:?}");
        }
    }

    #[test]
    fn the_wheel_is_the_lowest_straight() {
        let wheel = hand(["As", "2d", "3h", "4c", "5s"]);
        assert_eq!(wheel.category(), Straight);
        assert_eq!(wheel.ranks()[0], 5, "轮子顺子的最高点是 5");
        let six_high = hand(["2d", "3h", "4c", "5s", "6h"]);
        assert!(six_high > wheel, "6 高顺子必须赢 A-5 顺子");
        // 轮子不能与 QKA23 混为一谈
        let not_a_straight = hand(["Qs", "Kd", "Ah", "2c", "3s"]);
        assert_eq!(not_a_straight.category(), HighCard);
    }

    #[test]
    fn a_straight_flush_beats_four_of_a_kind() {
        let straight_flush = hand(["9s", "Ts", "Js", "Qs", "Ks"]);
        let quads = hand(["As", "Ad", "Ah", "Ac", "Ks"]);
        assert!(straight_flush > quads);
    }

    #[test]
    fn a_flush_is_compared_by_the_whole_sorted_sequence() {
        let higher = hand(["As", "Ks", "9s", "5s", "3s"]);
        let lower = hand(["As", "Ks", "9s", "5s", "2s"]);
        assert_eq!(higher.category(), Flush);
        assert!(higher > lower, "第 5 张同花决定胜负");
    }

    #[test]
    fn a_full_house_is_compared_by_trips_before_the_pair() {
        let kings_full = hand(["Ks", "Kd", "Kh", "2c", "2s"]);
        let queens_full = hand(["Qs", "Qd", "Qh", "Ac", "As"]);
        assert!(kings_full > queens_full, "三条点数优先于对子点数");
        let queens_with_aces = hand(["Qs", "Qd", "Qh", "Ac", "As"]);
        let queens_with_kings = hand(["Qs", "Qd", "Qh", "Kc", "Ks"]);
        assert!(queens_with_aces > queens_with_kings);
    }

    #[test]
    fn two_pair_is_compared_by_high_pair_then_low_pair_then_kicker() {
        let aces_kings = hand(["As", "Ad", "Kh", "Kc", "2s"]);
        let aces_queens = hand(["As", "Ad", "Qh", "Qc", "2s"]);
        assert!(aces_kings > aces_queens);
        let kings_queens = hand(["Ks", "Kd", "Qh", "Qc", "As"]);
        assert!(aces_queens > kings_queens);
        let kicker_high = hand(["As", "Ad", "Kh", "Kc", "Qs"]);
        let kicker_low = hand(["As", "Ad", "Kh", "Kc", "Js"]);
        assert!(kicker_high > kicker_low);
    }

    #[test]
    fn a_pair_is_compared_by_the_three_kickers_in_order() {
        let better = hand(["As", "Ad", "Kh", "Qc", "Js"]);
        let worse = hand(["As", "Ad", "Kh", "Qc", "Ts"]);
        assert!(better > worse);
        let pair_rank_wins = hand(["Ks", "Kd", "Ah", "Qc", "Js"]);
        assert!(better > pair_rank_wins, "对子点数优先于踢脚");
    }

    #[test]
    fn four_of_a_kind_is_compared_by_kicker_after_the_quad() {
        let high_kicker = hand(["9s", "9d", "9h", "9c", "As"]);
        let low_kicker = hand(["9s", "9d", "9h", "9c", "Ks"]);
        assert!(high_kicker > low_kicker);
        let tens = hand(["Ts", "Td", "Th", "Tc", "2s"]);
        assert!(tens > high_kicker, "四条点数优先于踢脚");
    }

    #[test]
    fn identical_hands_tie_regardless_of_suits() {
        let spades = hand(["As", "Kd", "9h", "5c", "2s"]);
        let mixed = hand(["Ah", "Kc", "9s", "5d", "2h"]);
        assert_eq!(spades, mixed);
        // 花色不参与高牌比较
        assert_eq!(
            hand(["As", "Ks", "Qs", "Js", "9s"]).ranks(),
            hand(["Ah", "Kh", "Qh", "Jh", "9h"]).ranks()
        );
    }

    #[test]
    fn seven_cards_pick_the_best_five() {
        // 公共牌四条 A，手里没用的牌不该降低牌力
        let quads = best(&["As", "Ad", "Ah", "Ac", "Kd", "7s", "2c"]);
        assert_eq!(quads.category(), FourOfAKind);
        assert_eq!(quads.ranks()[0], 14);
        assert_eq!(quads.ranks()[1], 13, "踢脚取最大的 K");

        // 三条 + 两对 → 葫芦
        let full_house = best(&["Ks", "Kd", "Kh", "9c", "9s", "2d", "3c"]);
        assert_eq!(full_house.category(), FullHouse);

        // 四张同花色 + 一张补同花
        let flush = best(&["As", "Ks", "9s", "5s", "2s", "Qd", "Jc"]);
        assert_eq!(flush.category(), Flush);
    }

    #[test]
    fn seven_cards_can_form_a_straight_using_five_of_them() {
        let straight = best(&["9s", "8d", "7h", "6c", "5s", "Ad", "2c"]);
        assert_eq!(straight.category(), Straight);
        assert!(straight > best(&["8s", "7d", "6h", "5c", "4s", "Ad", "2c"]));
    }

    #[test]
    fn a_board_that_plays_itself_ties() {
        // 公共牌是皇家同花顺，两名玩家的底牌不参与
        let one = best(&["As", "Ks", "Qs", "Js", "Ts", "2d", "3c"]);
        let two = best(&["As", "Ks", "Qs", "Js", "Ts", "9h", "8h"]);
        assert_eq!(one, two);
        assert_eq!(one.category(), StraightFlush);
    }

    #[test]
    fn exactly_five_cards_are_evaluated() {
        let five: Vec<Card> = ["As", "Ad", "Kh", "Qc", "2s"]
            .iter()
            .map(|text| Card::parse(text).unwrap())
            .collect();
        let rank = evaluate_best(&five).expect("恰好 5 张牌必须能评级");
        assert_eq!(rank.category(), Pair);
    }

    #[test]
    fn fewer_than_five_cards_have_no_rank() {
        let four: Vec<Card> = ["As", "Ks", "Qs", "Js"]
            .iter()
            .map(|text| Card::parse(text).unwrap())
            .collect();
        assert_eq!(evaluate_best(&four), None);
        assert_eq!(evaluate_best(&[]), None);
    }

    #[test]
    fn labels_name_the_category_and_the_deciding_ranks() {
        assert_eq!(hand(["As", "Ad", "9h", "5c", "2s"]).label(), "一对 A");
        assert_eq!(hand(["As", "Ad", "9h", "9c", "2s"]).label(), "两对 A 和 9");
        assert_eq!(hand(["As", "2d", "3h", "4c", "5s"]).label(), "顺子（5 高）");
        assert_eq!(hand(["As", "Ad", "Ah", "5c", "5s"]).label(), "葫芦 A 带 5");
        assert_eq!(
            hand(["As", "Ks", "Qs", "Js", "Ts"]).label(),
            "同花顺（A 高）"
        );
        assert_eq!(rank_text(14), "A");
    }
}
