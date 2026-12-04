//! The operator's settings, read once from its environment by `main`.

#[derive(Clone)]
pub struct Settings {
    pub namespace: String,
    pub vm_image: String,
}
