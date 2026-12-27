// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! PerMonitorV2 DPI & Multi-Monitor [`CaptureTransform`] + Set-of-Mark (SoM) Overlay Mapper.
//!
//! Handles arbitrary monitor arrangements including:
//! - Fractional and high-DPI scaling (`100%`, `125%`, `150%`, `200%`, etc.)
//! - Negative virtual-desktop origins (secondary monitors placed left of or above primary)
//! - Downscaled VLM capture buffers mapped reversibly back to exact OS physical pixels
//! - Set-of-Mark `[1]`, `[2]`, ... interactive bounding-box cataloging and click resolution

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors returned by DPI transform construction or Set-of-Mark resolution.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DpiError {
    #[error("invalid monitor dimensions: width={width}, height={height}")]
    InvalidMonitorDimensions { width: u32, height: u32 },

    #[error("invalid VLM capture dimensions: width={width}, height={height}")]
    InvalidVlmDimensions { width: u32, height: u32 },

    #[error("invalid DPI scale factor: {0}")]
    InvalidScaleFactor(String),

    #[error("unknown Set-of-Mark id [{mark_id}] in epoch {epoch}")]
    UnknownMark { mark_id: u32, epoch: u64 },
}

/// Physical pixel rectangle in virtual desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalRect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

impl PhysicalRect {
    /// Creates a new physical pixel rectangle.
    pub fn new(left: i32, top: i32, width: u32, height: u32) -> Self {
        Self {
            left,
            top,
            width,
            height,
        }
    }

    /// Returns the integer center point `(x, y)` in physical virtual-desktop coordinates.
    pub fn center(&self) -> (i32, i32) {
        let cx = i64::from(self.left) + i64::from(self.width / 2);
        let cy = i64::from(self.top) + i64::from(self.height / 2);
        (
            cx.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            cy.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        )
    }

    /// Returns `true` if either dimension is zero.
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// Physical geometry and PerMonitorV2 DPI scale factor of a single display monitor.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MonitorGeometry {
    /// Virtual desktop X origin in physical pixels (may be negative on left secondary displays).
    pub left_px: i32,
    /// Virtual desktop Y origin in physical pixels (may be negative on upper displays).
    pub top_px: i32,
    /// Monitor width in physical pixels.
    pub width_px: u32,
    /// Monitor height in physical pixels.
    pub height_px: u32,
    /// DPI scale factor (`1.0` = 96 DPI / 100%, `1.25` = 125%, `1.5` = 150%, `2.0` = 200%).
    pub scale_factor: f64,
}

impl MonitorGeometry {
    /// Constructs and validates a monitor geometry descriptor.
    pub fn new(
        left_px: i32,
        top_px: i32,
        width_px: u32,
        height_px: u32,
        scale_factor: f64,
    ) -> Result<Self, DpiError> {
        if width_px == 0 || height_px == 0 {
            return Err(DpiError::InvalidMonitorDimensions {
                width: width_px,
                height: height_px,
            });
        }
        if !scale_factor.is_finite() || scale_factor <= 0.0 {
            return Err(DpiError::InvalidScaleFactor(scale_factor.to_string()));
        }
        Ok(Self {
            left_px,
            top_px,
            width_px,
            height_px,
            scale_factor,
        })
    }

    /// Exclusive right edge in physical pixels (`i64` to prevent overflow).
    pub fn right_px(&self) -> i64 {
        i64::from(self.left_px) + i64::from(self.width_px)
    }

    /// Exclusive bottom edge in physical pixels (`i64` to prevent overflow).
    pub fn bottom_px(&self) -> i64 {
        i64::from(self.top_px) + i64::from(self.height_px)
    }

    /// Monitor width in logical device-independent pixels (DIPs).
    pub fn logical_width(&self) -> f64 {
        f64::from(self.width_px) / self.scale_factor
    }

    /// Monitor height in logical device-independent pixels (DIPs).
    pub fn logical_height(&self) -> f64 {
        f64::from(self.height_px) / self.scale_factor
    }

    /// Returns `true` if physical point `(x, y)` lies strictly inside this monitor.
    pub fn contains_physical(&self, x: i32, y: i32) -> bool {
        let xi = i64::from(x);
        let yi = i64::from(y);
        xi >= i64::from(self.left_px)
            && xi < self.right_px()
            && yi >= i64::from(self.top_px)
            && yi < self.bottom_px()
    }

    /// Clamps physical coordinates into `[left_px, left_px + width_px - 1]` and
    /// `[top_px, top_px + height_px - 1]`.
    pub fn clamp_physical(&self, x: i64, y: i64) -> (i32, i32) {
        let min_x = i64::from(self.left_px);
        let max_x = min_x + i64::from(self.width_px.saturating_sub(1));
        let min_y = i64::from(self.top_px);
        let max_y = min_y + i64::from(self.height_px.saturating_sub(1));

        let cx = x
            .clamp(min_x, max_x)
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let cy = y
            .clamp(min_y, max_y)
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        (cx, cy)
    }
}

/// Reversible coordinate transform between physical desktop pixels, logical DIPs,
/// and a captured VLM image frame.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CaptureTransform {
    pub monitor: MonitorGeometry,
    pub vlm_width: u32,
    pub vlm_height: u32,
}

impl CaptureTransform {
    /// Constructs and validates a [`CaptureTransform`].
    pub fn new(
        monitor: MonitorGeometry,
        vlm_width: u32,
        vlm_height: u32,
    ) -> Result<Self, DpiError> {
        // Re-validate monitor invariants in case MonitorGeometry was constructed via struct literal.
        let _ = MonitorGeometry::new(
            monitor.left_px,
            monitor.top_px,
            monitor.width_px,
            monitor.height_px,
            monitor.scale_factor,
        )?;
        if vlm_width == 0 || vlm_height == 0 {
            return Err(DpiError::InvalidVlmDimensions {
                width: vlm_width,
                height: vlm_height,
            });
        }
        Ok(Self {
            monitor,
            vlm_width,
            vlm_height,
        })
    }

    /// Maps VLM image coordinates `(x, y)` to clamped OS physical pixel coordinates.
    pub fn vlm_to_physical(&self, x: f64, y: f64) -> (i32, i32) {
        let vx = sanitize_clamped(x, 0.0, f64::from(self.vlm_width));
        let vy = sanitize_clamped(y, 0.0, f64::from(self.vlm_height));

        let scale_x = f64::from(self.monitor.width_px) / f64::from(self.vlm_width);
        let scale_y = f64::from(self.monitor.height_px) / f64::from(self.vlm_height);

        let phys_x = (f64::from(self.monitor.left_px) + vx * scale_x).round() as i64;
        let phys_y = (f64::from(self.monitor.top_px) + vy * scale_y).round() as i64;
        self.monitor.clamp_physical(phys_x, phys_y)
    }

    /// Maps OS physical pixel coordinates `(x, y)` to clamped VLM image coordinates.
    pub fn physical_to_vlm(&self, x: i32, y: i32) -> (f64, f64) {
        let (cx, cy) = self.monitor.clamp_physical(i64::from(x), i64::from(y));
        let rel_x = (i64::from(cx) - i64::from(self.monitor.left_px)) as f64;
        let rel_y = (i64::from(cy) - i64::from(self.monitor.top_px)) as f64;

        let vlm_x = rel_x * (f64::from(self.vlm_width) / f64::from(self.monitor.width_px));
        let vlm_y = rel_y * (f64::from(self.vlm_height) / f64::from(self.monitor.height_px));

        (
            sanitize_clamped(vlm_x, 0.0, f64::from(self.vlm_width)),
            sanitize_clamped(vlm_y, 0.0, f64::from(self.vlm_height)),
        )
    }

    /// Maps monitor-relative logical DIP coordinates `(x, y)` to clamped OS physical pixels.
    pub fn logical_to_physical(&self, x: f64, y: f64) -> (i32, i32) {
        let lx = sanitize_clamped(x, 0.0, self.monitor.logical_width());
        let ly = sanitize_clamped(y, 0.0, self.monitor.logical_height());

        let phys_x =
            (f64::from(self.monitor.left_px) + lx * self.monitor.scale_factor).round() as i64;
        let phys_y =
            (f64::from(self.monitor.top_px) + ly * self.monitor.scale_factor).round() as i64;
        self.monitor.clamp_physical(phys_x, phys_y)
    }

    /// Maps OS physical pixel coordinates `(x, y)` back to monitor-relative logical DIPs.
    pub fn physical_to_logical(&self, x: i32, y: i32) -> (f64, f64) {
        let (cx, cy) = self.monitor.clamp_physical(i64::from(x), i64::from(y));
        let rel_x = (i64::from(cx) - i64::from(self.monitor.left_px)) as f64;
        let rel_y = (i64::from(cy) - i64::from(self.monitor.top_px)) as f64;
        (
            rel_x / self.monitor.scale_factor,
            rel_y / self.monitor.scale_factor,
        )
    }

    /// Maps normalized `[0.0, 1.0]` coordinates to clamped OS physical pixel coordinates.
    pub fn normalized_to_physical(&self, norm_x: f64, norm_y: f64) -> (i32, i32) {
        let nx = sanitize_clamped(norm_x, 0.0, 1.0);
        let ny = sanitize_clamped(norm_y, 0.0, 1.0);
        self.vlm_to_physical(
            nx * f64::from(self.vlm_width),
            ny * f64::from(self.vlm_height),
        )
    }

    /// Projects a physical bounding rectangle into VLM image space `(x, y, width, height)`.
    pub fn physical_rect_to_vlm(&self, rect: PhysicalRect) -> (f64, f64, f64, f64) {
        let (x0, y0) = self.physical_to_vlm(rect.left, rect.top);
        let right = i64::from(rect.left) + i64::from(rect.width);
        let bottom = i64::from(rect.top) + i64::from(rect.height);
        let (rx, ry) = self.monitor.clamp_physical(right, bottom);
        let (x1, y1) = self.physical_to_vlm(rx, ry);
        (x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
    }
}

fn sanitize_clamped(val: f64, min: f64, max: f64) -> f64 {
    if val.is_nan() {
        min
    } else if val.is_infinite() {
        if val.is_sign_positive() { max } else { min }
    } else {
        val.clamp(min, max)
    }
}

/// Single interactive UI element tagged inside a [`SetOfMarkCatalog`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarkEntry {
    /// 1-indexed overlay tag number (`[1]`, `[2]`, ...).
    pub mark_id: u32,
    /// Control role (e.g. `Button`, `Edit`, `link`).
    pub role: String,
    /// Human-readable label or accessible name.
    pub label: String,
    /// Bounding box in physical desktop pixels.
    pub physical_rect: PhysicalRect,
    /// Optional bounding box projected into VLM capture space `(x, y, width, height)`.
    pub vlm_rect: Option<(f64, f64, f64, f64)>,
    /// Optional linkage to an AX/UIA reference ID (e.g. `"e3"` or `"u4"`).
    pub source_ref: Option<String>,
}

/// Set-of-Mark (SoM) catalog assigning sequential `[1]`, `[2]`, ... tags to interactive
/// UI bounding boxes and resolving clicks deterministically by mark ID.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetOfMarkCatalog {
    pub epoch: u64,
    pub transform: Option<CaptureTransform>,
    entries: Vec<MarkEntry>,
    index: HashMap<u32, usize>,
}

impl SetOfMarkCatalog {
    /// Creates an empty Set-of-Mark catalog for the given snapshot epoch.
    pub fn new(epoch: u64, transform: Option<CaptureTransform>) -> Self {
        Self {
            epoch,
            transform,
            entries: Vec::new(),
            index: HashMap::new(),
        }
    }

    /// Registers a bounding box and returns its assigned 1-indexed mark ID.
    pub fn add_mark(
        &mut self,
        role: impl Into<String>,
        label: impl Into<String>,
        physical_rect: PhysicalRect,
        source_ref: Option<String>,
    ) -> u32 {
        let mark_id = (self.entries.len() as u32) + 1;
        let vlm_rect = self
            .transform
            .map(|t| t.physical_rect_to_vlm(physical_rect));
        let idx = self.entries.len();
        self.entries.push(MarkEntry {
            mark_id,
            role: role.into(),
            label: label.into(),
            physical_rect,
            vlm_rect,
            source_ref,
        });
        self.index.insert(mark_id, idx);
        mark_id
    }

    /// Looks up a mark entry by its 1-indexed tag ID.
    pub fn get(&self, mark_id: u32) -> Option<&MarkEntry> {
        self.index
            .get(&mark_id)
            .and_then(|idx| self.entries.get(*idx))
    }

    /// Returns all registered marks in assignment order.
    pub fn entries(&self) -> &[MarkEntry] {
        &self.entries
    }

    /// Number of registered marks.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no marks have been registered.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Resolves the physical click center `(x, y)` for `mark_id`, clamped to the
    /// configured monitor bounds if a [`CaptureTransform`] is attached.
    pub fn resolve_click_physical(&self, mark_id: u32) -> Result<(i32, i32), DpiError> {
        let entry = self.get(mark_id).ok_or(DpiError::UnknownMark {
            mark_id,
            epoch: self.epoch,
        })?;
        let (cx, cy) = entry.physical_rect.center();
        match self.transform {
            Some(t) => Ok(t.monitor.clamp_physical(i64::from(cx), i64::from(cy))),
            None => Ok((cx, cy)),
        }
    }

    /// Resolves the VLM image click center `(x, y)` for `mark_id`.
    pub fn resolve_click_vlm(&self, mark_id: u32) -> Result<(f64, f64), DpiError> {
        let (px, py) = self.resolve_click_physical(mark_id)?;
        match self.transform {
            Some(t) => Ok(t.physical_to_vlm(px, py)),
            None => Ok((f64::from(px), f64::from(py))),
        }
    }

    /// Renders a compact legend listing all marks for VLM prompts.
    pub fn render_legend(&self) -> String {
        let mut out = format!("# som epoch={} marks={}\n", self.epoch, self.entries.len());
        for entry in &self.entries {
            let (cx, cy) = entry.physical_rect.center();
            let ref_part = match entry.source_ref.as_deref() {
                Some(r) => format!(" [ref={r}]"),
                None => String::new(),
            };
            out.push_str(&format!(
                "[{}] {} \"{}\"{} @({}, {})\n",
                entry.mark_id,
                entry.role,
                escape_quotes(&entry.label),
                ref_part,
                cx,
                cy
            ));
        }
        out
    }
}

fn escape_quotes(s: &str) -> String {
    s.replace('"', "\\\"").replace(['\n', '\r'], " ")
}
