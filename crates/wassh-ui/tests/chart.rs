//! A chart's columns go in as one mesh. A filled shape per column is feathered into
//! transparency on every edge, which leaves a stripe wherever two columns meet.

use egui::Color32;
use wassh_core::Palette;
use wassh_ui::widgets::chart::{Layer, stacked_chart};

const SAMPLES: usize = 60;
/// The card behind the bands, the bands, and the total line.
const SHAPES: usize = 3;

#[test]
fn stacked_bands_are_drawn_in_one_shape() {
    let palette = Palette::dark();
    let values: Vec<f32> = (0..SAMPLES).map(|index| index as f32).collect();
    let ctx = egui::Context::default();
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(300.0, 90.0),
        )),
        ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        let series = [Layer {
            values: &values,
            colour: Color32::from_rgb(227, 93, 106),
        }];
        stacked_chart(ui, &palette, &series, 60.0);
    });
    output.textures_delta.clear();
    assert_eq!(
        output.shapes.len(),
        SHAPES,
        "one shape per column brings back a stripe per column"
    );
}
