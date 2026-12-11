mod crop_box;
mod repack;
mod uv_crop;

#[cfg(test)]
mod tests;

use packprune_pass::Pass;

pub fn passes() -> Vec<Box<dyn Pass>> {
    vec![
        Box::new(uv_crop::UvCrop {
            particles: false,
            repack: false,
        }),
        Box::new(uv_crop::UvCrop {
            particles: true,
            repack: false,
        }),
        Box::new(uv_crop::UvCrop {
            particles: false,
            repack: true,
        }),
        Box::new(uv_crop::UvCrop {
            particles: true,
            repack: true,
        }),
    ]
}
