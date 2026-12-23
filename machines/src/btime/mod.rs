//! Data East's btime board, and the games that run on it.
//!
//! | Module | What it is |
//! |---|---|
//! | [`board`] | the shared hardware, as `BtimeBoard` plus a `BtimeConfig` per game |
//! | [`burgertime`] | BurgerTime, the only game on it in the registry today |
//!
//! Named for the board rather than for Data East, like every other family here.
//! The directory holds one game so far and the board is explicitly built for
//! more: `BtimeConfig` describes the variation points for Bump'n'Jump,
//! Lock'n'Chase, Zoar and Disco No.1, so the next of those has a home rather
//! than a reason to re-flatten this.

pub mod board;
pub mod burgertime;
