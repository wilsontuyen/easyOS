//! `ui_core`: lõi giao diện thuần logic của Easy OS, không phụ thuộc kernel.
//! Chứa các kiểu nền tảng (geom) và chuỗi cố định (fixed_str) để có thể chạy
//! `cargo test` trên host và bắt sạch lỗi UTF-8/cursor/bounds trước khi build ISO.

#![no_std]
#![allow(dead_code)]

pub mod geom;
