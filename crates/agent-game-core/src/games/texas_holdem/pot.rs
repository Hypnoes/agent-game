//! 边池：把一手牌的总投入切成可以分别结算的池子。
//!
//! 分池的输入是每名玩家本手的总投入与是否弃牌，输出是按投入层级从主池到最外层
//! 边池排列的池子与无人跟注的退还额。四个必须成立的结论：
//!
//! 1. **弃牌者的筹码进池，但他不再是任何池子的争夺者**。
//! 2. **单一玩家的超额投入原路退还**：某人的投入高于其他所有人时，高出的部分
//!    没有任何人跟注，不属于可争夺的池子。
//! 3. **死钱层并入下方的池**：某层跨过去时若只剩弃牌者的投入（弃牌者的总投入
//!    可以高于所有未弃牌玩家），该层没有争夺者，它的筹码并入下方最近的、有
//!    争夺者的池，由那个池的赢家拿走；因此每一层要么有争夺者，要么被合并掉。
//! 4. **池额之和加退还额等于总投入**：分池不创造也不丢弃筹码。
//!
//! `split` 与 `layers` 只做结构与守恒；"每个池都有牌型可比"由调用方保证
//! （引擎在摊牌时为每名未弃牌玩家提供牌型）。[`distribute`] 对没有争夺者的池
//! 返回错误，而不是静默跳过。

use agent_game_server_infra::error::EngineError;

use super::hand::HandRank;

/// 一名玩家本手的投入与状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contribution {
    /// 座位号。
    pub seat: usize,
    /// 本手累计投入的筹码。
    pub total: i64,
    /// 是否已经弃牌。
    pub folded: bool,
}

/// 一个可以争夺的池。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pot {
    /// 池额。
    pub amount: i64,
    /// 有资格争夺的座位，按座位号升序。
    pub eligible: Vec<usize>,
}

/// 分池结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PotSplit {
    /// 可争夺的池，从主池到最外层边池，金额按层级递推。
    pub pots: Vec<Pot>,
    /// 无人跟注的超额投入，按座位退还。
    pub refunds: Vec<(usize, i64)>,
}

impl PotSplit {
    /// 池额之和。
    #[must_use]
    pub fn total_pots(&self) -> i64 {
        self.pots.iter().map(|pot| pot.amount).sum()
    }

    /// 退还额之和。
    #[must_use]
    pub fn total_refunds(&self) -> i64 {
        self.refunds.iter().map(|(_, amount)| *amount).sum()
    }
}

/// 由每名玩家的投入构建边池。
///
/// 分层规则：把投入额从低到高切成层级 `(0, level_1]`、`(level_1, level_2]`…
/// 每一层是一个池；池额是该层所有玩家的增量之和，有资格的玩家是未弃牌且总投入
/// 不低于该层上限的玩家。只剩弃牌者投入的层作为死钱并入下方最近的池，因此只要
/// 有一名未弃牌玩家，返回的每个池都有争夺者。
#[must_use]
pub fn split(contributions: &[Contribution]) -> PotSplit {
    let mut effective: Vec<(usize, i64, bool)> = contributions
        .iter()
        .map(|entry| (entry.seat, entry.total.max(0), entry.folded))
        .collect();

    let top = effective
        .iter()
        .map(|(_, total, _)| *total)
        .max()
        .unwrap_or(0);
    if top == 0 {
        return PotSplit::default();
    }

    // 唯一最高投入者：高过第二名的部分无人跟注，原路退还。
    let top_seats: Vec<usize> = effective
        .iter()
        .filter(|(_, total, _)| *total == top)
        .map(|(seat, _, _)| *seat)
        .collect();
    let mut refunds = Vec::new();
    if top_seats.len() == 1 {
        let seat = top_seats[0];
        let second = effective
            .iter()
            .filter(|(other, _, _)| *other != seat)
            .map(|(_, total, _)| *total)
            .max()
            .unwrap_or(0);
        refunds.push((seat, top - second));
        for (other, total, _) in &mut effective {
            if *other == seat {
                *total = second;
            }
        }
    }

    PotSplit {
        pots: layered(&effective),
        refunds,
    }
}

/// 由每名玩家的当前投入构建分层池，不做"无人跟注退回"。
///
/// 与 [`split`] 的区别只在退还：进行中的一手还没有结论，公开视图展示的是
/// 原始分层结构，因此各层金额之和等于已投入总额。结算走 [`split`]。
#[must_use]
pub fn layers(contributions: &[Contribution]) -> Vec<Pot> {
    let effective: Vec<(usize, i64, bool)> = contributions
        .iter()
        .map(|entry| (entry.seat, entry.total.max(0), entry.folded))
        .collect();
    layered(&effective)
}

/// 由投入额分层，并把没有争夺者的死钱层并入下方最近的池。
fn layered(effective: &[(usize, i64, bool)]) -> Vec<Pot> {
    let mut levels: Vec<i64> = effective
        .iter()
        .map(|(_, total, _)| *total)
        .filter(|total| *total != 0)
        .collect();
    levels.sort_unstable();
    levels.dedup();

    let mut pots: Vec<Pot> = Vec::new();
    let mut previous = 0;
    for level in levels {
        let amount: i64 = effective
            .iter()
            .map(|(_, total, _)| ((*total).min(level) - (*total).min(previous)).max(0))
            .sum();
        let eligible: Vec<usize> = effective
            .iter()
            .filter(|(_, total, folded)| !*folded && *total >= level)
            .map(|(seat, _, _)| *seat)
            .collect();
        let pot = Pot { amount, eligible };
        // 未弃牌玩家的投入定义了自己的层，因此最底层一定有争夺者；空的只可能是
        // 更高的、只剩弃牌者投入的层，把它并进下方最近的池即可。
        if pot.eligible.is_empty()
            && let Some(lower) = pots.last_mut()
        {
            lower.amount += pot.amount;
        } else {
            pots.push(pot);
        }
        previous = level;
    }
    pots
}

/// 按牌力把每个池分配给争夺者。
///
/// `ranks[seat]` 是这名玩家的牌型；弃牌玩家或座位越界时为 `None`。并列最强时
/// 均分，不能整除的零头从庄家左手边按座位顺序分给赢家。
///
/// 返回每个座位赢得的筹码，长度为 `seat_count`。调用方负责把
/// [`PotSplit::refunds`] 加到同一份结果上——退还额不是赢来的，不参与牌力比较。
///
/// # Errors
/// 某个池没有任何可比较的争夺者（`eligible` 为空、座位越界、或对应牌型缺失）
/// 时返回错误，而不是让这部分筹码静默消失。
pub fn distribute(
    pots: &[Pot],
    ranks: &[Option<HandRank>],
    button: usize,
    seat_count: usize,
) -> Result<Vec<i64>, EngineError> {
    let mut awards = vec![0_i64; seat_count];
    let rank_of = |seat: usize| ranks.get(seat).copied().flatten();

    for pot in pots {
        if pot.eligible.iter().any(|seat| *seat >= seat_count) {
            return Err(EngineError::invalid(format!(
                "池里有越界的争夺者座位: {:?}（座位数 {seat_count}）",
                pot.eligible
            )));
        }
        let contenders: Vec<usize> = pot
            .eligible
            .iter()
            .copied()
            .filter(|seat| rank_of(*seat).is_some())
            .collect();
        let Some(best) = contenders.iter().filter_map(|seat| rank_of(*seat)).max() else {
            return Err(EngineError::invalid(format!(
                "池额 {} 没有可比较的争夺者: {:?}",
                pot.amount, pot.eligible
            )));
        };
        let winners: Vec<usize> = contenders
            .into_iter()
            .filter(|seat| rank_of(*seat) == Some(best))
            .collect();
        let winner_count = i64::try_from(winners.len()).unwrap_or(1);
        let share = pot.amount / winner_count;
        let mut remainder = pot.amount % winner_count;
        for seat in &winners {
            awards[*seat] += share;
        }
        for offset in 1..=seat_count {
            if remainder == 0 {
                break;
            }
            let seat = (button + offset) % seat_count;
            if winners.contains(&seat) {
                awards[seat] += 1;
                remainder -= 1;
            }
        }
    }
    Ok(awards)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::games::texas_holdem::cards::Card;
    use crate::games::texas_holdem::hand::evaluate_five;

    fn ranks(texts: [&str; 5]) -> HandRank {
        let cards = texts.map(|text| Card::parse(text).unwrap());
        evaluate_five(&cards)
    }

    fn contribution(seat: usize, total: i64, folded: bool) -> Contribution {
        Contribution {
            seat,
            total,
            folded,
        }
    }

    #[test]
    fn a_single_pot_goes_to_the_best_hand() {
        let split = split(&[contribution(0, 100, false), contribution(1, 100, false)]);
        assert_eq!(
            split.pots,
            vec![Pot {
                amount: 200,
                eligible: vec![0, 1]
            }]
        );
        assert!(split.refunds.is_empty(), "应当为空");

        let ranks = vec![
            Some(ranks(["As", "Ad", "Kh", "9c", "2s"])),
            Some(ranks(["Ks", "Kd", "Qh", "9c", "2s"])),
        ];
        assert_eq!(distribute(&split.pots, &ranks, 0, 2).unwrap(), vec![200, 0]);
    }

    #[test]
    fn an_equal_hand_splits_the_pot() {
        let split = split(&[contribution(0, 100, false), contribution(1, 100, false)]);
        let aces = ranks(["As", "Ad", "Kh", "9c", "2s"]);
        let aces_other_suits = ranks(["Ah", "Ac", "Kh", "9c", "2s"]);
        assert_eq!(aces, aces_other_suits);
        let ranks = vec![Some(aces), Some(aces_other_suits)];
        assert_eq!(
            distribute(&split.pots, &ranks, 0, 2).unwrap(),
            vec![100, 100]
        );
    }

    #[test]
    fn odd_chips_start_left_of_the_button() {
        // 池额 101，两人均分：基数 50，余 1。庄家是 2 号座位，左手边是 0 号
        // 座位——0 号先拿零头。
        let pots = vec![Pot {
            amount: 101,
            eligible: vec![0, 1],
        }];
        let aces = ranks(["As", "Ad", "Kh", "9c", "2s"]);
        let ranks = vec![Some(aces), Some(aces), None];
        assert_eq!(distribute(&pots, &ranks, 2, 3).unwrap(), vec![51, 50, 0]);
        // 庄家换到 0 号，左手边是 1 号座位
        assert_eq!(distribute(&pots, &ranks, 0, 3).unwrap(), vec![50, 51, 0]);
    }

    #[test]
    fn layers_keep_the_unmatched_bet_inside_the_pots() {
        // 进行中的视图不做退还：两层金额之和等于投入总额 30。
        let pots = layers(&[contribution(0, 10, false), contribution(1, 20, false)]);
        assert_eq!(
            pots,
            vec![
                Pot {
                    amount: 20,
                    eligible: vec![0, 1]
                },
                Pot {
                    amount: 10,
                    eligible: vec![1]
                },
            ]
        );
        assert_eq!(pots.iter().map(|pot| pot.amount).sum::<i64>(), 30);
    }

    #[test]
    fn a_folded_player_contributes_but_cannot_win() {
        let split = split(&[
            contribution(0, 100, true),
            contribution(1, 100, false),
            contribution(2, 100, false),
        ]);
        assert_eq!(
            split.pots,
            vec![Pot {
                amount: 300,
                eligible: vec![1, 2]
            }]
        );
        let ranks = vec![
            None,
            Some(ranks(["Ks", "Kd", "Qh", "9c", "2s"])),
            Some(ranks(["As", "Ad", "Kh", "9c", "2s"])),
        ];
        assert_eq!(
            distribute(&split.pots, &ranks, 0, 3).unwrap(),
            vec![0, 0, 300]
        );
    }

    #[test]
    fn side_pots_layer_by_contribution() {
        // A 全下 50，B 全下 100，C 跟到 100。主池 150 三人争，边池 100 由 B、C 争。
        let split = split(&[
            contribution(0, 50, false),
            contribution(1, 100, false),
            contribution(2, 100, false),
        ]);
        assert_eq!(
            split.pots,
            vec![
                Pot {
                    amount: 150,
                    eligible: vec![0, 1, 2]
                },
                Pot {
                    amount: 100,
                    eligible: vec![1, 2]
                },
            ]
        );
        // A 的牌最好，B 次之，C 最差：A 拿主池，B 拿边池。
        let ranks = vec![
            Some(ranks(["As", "Ad", "Kh", "9c", "2s"])),
            Some(ranks(["Ks", "Kd", "Qh", "9c", "4s"])),
            Some(ranks(["Qs", "Qd", "Jh", "9c", "4s"])),
        ];
        assert_eq!(
            distribute(&split.pots, &ranks, 0, 3).unwrap(),
            vec![150, 100, 0]
        );
        assert_eq!(split.total_pots(), 250, "分池不创造也不丢弃筹码");
    }

    #[test]
    fn a_three_way_layer_is_split_between_the_two_deepest_players() {
        let split = split(&[
            contribution(0, 30, false),
            contribution(1, 100, false),
            contribution(2, 100, false),
        ]);
        assert_eq!(split.pots.len(), 2);
        assert_eq!(split.pots[0].amount, 90, "30 × 3");
        assert_eq!(split.pots[0].eligible, vec![0, 1, 2]);
        assert_eq!(split.pots[1].amount, 140, "70 × 2");
        assert_eq!(split.pots[1].eligible, vec![1, 2]);
        assert_eq!(split.total_pots(), 230);
    }

    #[test]
    fn an_unmatched_bet_is_returned_to_its_owner() {
        // A 投 100，B 只有 50：多出的 50 无人跟注，原路退还给 A。
        let split = split(&[contribution(0, 100, false), contribution(1, 50, false)]);
        assert_eq!(split.refunds, vec![(0, 50)]);
        assert_eq!(
            split.pots,
            vec![Pot {
                amount: 100,
                eligible: vec![0, 1]
            }]
        );

        let aces = ranks(["As", "Ad", "Kh", "9c", "2s"]);
        let kings = ranks(["Ks", "Kd", "Qh", "9c", "4s"]);
        let ranks = vec![Some(aces), Some(kings)];
        let mut awards = distribute(&split.pots, &ranks, 0, 2).unwrap();
        for (seat, amount) in &split.refunds {
            awards[*seat] += amount;
        }
        assert_eq!(awards, vec![150, 0]);
        assert_eq!(
            split.total_pots() + split.total_refunds(),
            150,
            "池额 + 退还额 = 总投入"
        );
    }

    #[test]
    fn a_tie_at_the_top_level_refunds_nothing() {
        let split = split(&[contribution(0, 100, false), contribution(1, 100, false)]);
        assert!(split.refunds.is_empty(), "应当为空");
    }

    #[test]
    fn an_empty_hand_has_no_pots_and_awards_nothing() {
        let split = split(&[]);
        assert!(split.pots.is_empty(), "应当为空");
        assert!(split.refunds.is_empty(), "应当为空");
        assert_eq!(split.total_pots(), 0);
        assert_eq!(distribute(&[], &[], 0, 2).unwrap(), vec![0, 0]);
    }

    #[test]
    fn a_single_empty_contribution_produces_nothing() {
        let split = split(&[contribution(0, 0, false)]);
        assert!(split.pots.is_empty(), "应当为空");
        assert!(split.refunds.is_empty(), "应当为空");
    }

    #[test]
    fn zero_contributions_do_not_produce_empty_pots() {
        let split = split(&[contribution(0, 0, false), contribution(1, 0, false)]);
        assert!(split.pots.is_empty(), "应当为空");
        assert!(split.refunds.is_empty(), "应当为空");
    }

    #[test]
    fn a_pot_without_contenders_is_an_error() {
        // 引擎的摊牌总会为未弃牌玩家提供牌型，因此"有池却没有可比的争夺者"
        // 说明调用方漏了牌型。这里锁定：它返回错误，而不是让筹码静默消失。
        let pots = vec![Pot {
            amount: 50,
            eligible: vec![0, 1],
        }];
        let error = distribute(&pots, &[None, None], 0, 2).unwrap_err();
        assert!(error.to_string().contains("没有可比较的争夺者"), "{error}");
    }

    #[test]
    fn dead_money_layers_are_merged_into_the_pot_below() {
        // 两名弃牌者各投 20，两名未弃牌者只投 10：高出的 20 没有争夺者，
        // 作为死钱并进下方那个有争夺者的池，由它的赢家拿走。
        let split = split(&[
            contribution(0, 10, false),
            contribution(1, 10, false),
            contribution(2, 20, true),
            contribution(3, 20, true),
        ]);
        assert_eq!(
            split.pots,
            vec![Pot {
                amount: 60,
                eligible: vec![0, 1]
            }]
        );
        assert!(split.refunds.is_empty(), "应当为空");
        assert_eq!(split.total_pots(), 60, "分池不创造也不丢弃筹码");
        let aces = ranks(["As", "Ad", "Kh", "9c", "2s"]);
        let kings = ranks(["Ks", "Kd", "Qh", "9c", "4s"]);
        assert_eq!(
            distribute(&split.pots, &[Some(aces), Some(kings)], 0, 4).unwrap(),
            vec![60, 0, 0, 0]
        );
    }

    #[test]
    fn a_dead_layer_above_a_contested_side_pot_joins_the_pot_below() {
        // 未弃牌：0 号 50、1 号 30；弃牌者 2 号 100（超出 50 的部分先退还）。
        let split = split(&[
            contribution(0, 50, false),
            contribution(1, 30, false),
            contribution(2, 100, true),
        ]);
        assert_eq!(
            split.pots,
            vec![
                Pot {
                    amount: 90,
                    eligible: vec![0, 1]
                },
                Pot {
                    amount: 40,
                    eligible: vec![0]
                },
            ]
        );
        assert_eq!(split.total_pots() + split.total_refunds(), 180);
    }

    #[test]
    fn defenders_are_compared_only_inside_their_pot() {
        // A 全下 10，B、C 各 100。边池由 B、C 争，A 的短码不影响边池归属。
        let split = split(&[
            contribution(0, 10, false),
            contribution(1, 100, false),
            contribution(2, 100, false),
        ]);
        let ranks = vec![
            Some(ranks(["As", "Ad", "Kh", "9c", "2s"])),
            Some(ranks(["Ks", "Kd", "Qh", "9c", "2s"])),
            Some(ranks(["Qs", "Qd", "Jh", "9c", "2s"])),
        ];
        // A 主池 30，边池 180 由 B 拿。
        assert_eq!(
            distribute(&split.pots, &ranks, 0, 3).unwrap(),
            vec![30, 180, 0]
        );
    }
}
