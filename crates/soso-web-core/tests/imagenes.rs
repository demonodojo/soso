//! JPEG reales (generados con PIL) por el decodificador de soso-web.

use soso_web_core::imagen::decodificar;

#[test]
fn jpeg_pequeno() {
    let img = decodificar(include_bytes!("datos/prueba.jpg")).expect("JPEG");
    assert_eq!((img.w, img.h), (16, 8));
    let px = |x: u32, y: u32| {
        let o = ((y * img.w + x) * 4) as usize;
        [img.rgba[o], img.rgba[o + 1], img.rgba[o + 2], img.rgba[o + 3]]
    };
    let [r, g, b, a] = px(2, 4);
    assert!(r > 170 && g < 70 && b < 80 && a == 255, "{:?}", px(2, 4));
    let [r, _, b, _] = px(13, 4);
    assert!(r < 60 && b > 180, "{:?}", px(13, 4));
}

#[test]
fn jpeg_grande_se_reduce() {
    let img = decodificar(include_bytes!("datos/grande.jpg")).expect("JPEG");
    assert_eq!((img.w, img.h), (512, 256));
    assert!(img.rgba[1] > 180);
}
