use image::{DynamicImage, GrayImage, GrayAlphaImage};
use std::hint::black_box;
use std::io::Write;
use std::time::Instant;
struct DecodedImage { width:u32, height:u32, pixels:Vec<u8> }
struct PreparedImage { width:u32, height:u32, pixels:Vec<u8> }
impl From<DecodedImage> for PreparedImage {
 fn from(image:DecodedImage)->Self{Self{width:image.width,height:image.height,pixels:image.pixels}}
}
fn decoded_rgba(image: image::DynamicImage) -> DecodedImage {
    let rgba = image.into_rgba8();
    DecodedImage {
        width: rgba.width(),
        height: rgba.height(),
        pixels: rgba.into_raw(),
    }
}

fn reference(image: image::DynamicImage) -> PreparedImage {
    let image::DynamicImage::ImageRgb8(rgb) = image else {
        return prepare_surface_pixels(decoded_rgba(image));
    };
    // Opaque RGB needs no premultiplication. Emit Cairo's native-endian
    // ARGB32 directly, avoiding a second traversal of the full RGBA buffer.
    let (width, height) = rgb.dimensions();
    let mut pixels = Vec::with_capacity(rgb.as_raw().len() / 3 * 4);
    for &[r, g, b] in rgb.as_raw().as_chunks::<3>().0 {
        let value = u32::from_be_bytes([255, r, g, b]);
        pixels.extend_from_slice(&value.to_ne_bytes());
    }
    PreparedImage::from(DecodedImage {
        pixels,
        width,
        height,
    })
}

pub(crate) fn prepare_surface_pixels(mut decoded: DecodedImage) -> PreparedImage {
    for p in decoded.pixels.as_chunks_mut::<4>().0 {
        if p[3] == 255 {
            #[cfg(target_endian = "little")]
            p.swap(0, 2);
            #[cfg(target_endian = "big")]
            p.rotate_right(1);
            continue;
        }
        let a = u32::from(p[3]);
        let value = (a << 24)
            | ((u32::from(p[0]) * a / 255) << 16)
            | ((u32::from(p[1]) * a / 255) << 8)
            | (u32::from(p[2]) * a / 255);
        p.copy_from_slice(&value.to_ne_bytes());
    }
    decoded.into()
}

fn prepare_gray_surface(width: u32, height: u32, bytes: &[u8], alpha: bool) -> PreparedImage {
    let mut pixels = vec![0; width as usize * height as usize * 4];
    let out = pixels.as_chunks_mut::<4>().0;
    if alpha {
        for (&[l, a], pixel) in bytes.as_chunks::<2>().0.iter().zip(out) {
            let l = (u32::from(l) * u32::from(a) / 255) as u8;
            *pixel = u32::from_be_bytes([a, l, l, l]).to_ne_bytes();
        }
    } else {
        for (&l, pixel) in bytes.iter().zip(out) {
            *pixel = u32::from_be_bytes([255, l, l, l]).to_ne_bytes();
        }
    }
    PreparedImage::from(DecodedImage {
        pixels,
        width,
        height,
    })
}

fn prepare_image(image: image::DynamicImage) -> PreparedImage {
    let image = match image {
        image::DynamicImage::ImageLuma8(gray)
            if gray.color_space() == image::metadata::Cicp::SRGB
                && gray.as_raw().len() == gray.width() as usize * gray.height() as usize =>
        {
            return prepare_gray_surface(gray.width(), gray.height(), gray.as_raw(), false);
        }
        image::DynamicImage::ImageLumaA8(gray)
            if gray.color_space() == image::metadata::Cicp::SRGB
                && gray.as_raw().len() == gray.width() as usize * gray.height() as usize * 2 =>
        {
            return prepare_gray_surface(gray.width(), gray.height(), gray.as_raw(), true);
        }
        image => image,
    };
    let image::DynamicImage::ImageRgb8(rgb) = image else {
        return prepare_surface_pixels(decoded_rgba(image));
    };
    // Opaque RGB needs no premultiplication. Emit Cairo's native-endian
    // ARGB32 directly, avoiding a second traversal of the full RGBA buffer.
    let (width, height) = rgb.dimensions();
    let mut pixels = Vec::with_capacity(rgb.as_raw().len() / 3 * 4);
    for &[r, g, b] in rgb.as_raw().as_chunks::<3>().0 {
        let value = u32::from_be_bytes([255, r, g, b]);
        pixels.extend_from_slice(&value.to_ne_bytes());
    }
    PreparedImage::from(DecodedImage {
        pixels,
        width,
        height,
    })
}

fn make(w:u32,h:u32,alpha:bool,texture:bool)->DynamicImage {
    let lut=|x:u32,y:u32|if texture {(x.wrapping_mul(97)^y.wrapping_mul(187)) as u8}else{((x/71)*13+(y/31)*19)as u8};
    if alpha{DynamicImage::ImageLumaA8(GrayAlphaImage::from_fn(w,h,|x,y|image::LumaA([lut(x,y),if texture{(x.wrapping_mul(131)^y.wrapping_mul(59))as u8}else{[0,127,255][(x/256%3)as usize]}])))}
    else{DynamicImage::ImageLuma8(GrayImage::from_fn(w,h,|x,y|image::Luma([lut(x,y)])))}
}
fn main(){
    let args:Vec<_>=std::env::args().collect();
    let w=args[2].parse().unwrap(); let h=args[3].parse().unwrap();let alpha=args[4]=="a";let texture=args[5]=="1";
    let im=make(w,h,alpha,texture);let t=Instant::now();
    let result=match args[1].as_str(){"a"=>reference(black_box(im)),"b"=>prepare_image(black_box(im)),_=>panic!()};
    eprintln!("{} {} {}",t.elapsed().as_nanos(),result.width,result.height);
    std::io::stdout().write_all(&result.pixels).unwrap();
}
    #[test]
    fn prepared_gray_and_alpha_match_reference_all_luminance_alpha_values() {
        let gray = image::GrayImage::from_fn(256, 17, |x, y| image::Luma([(x ^ y) as u8]));
        let alpha =
            image::GrayAlphaImage::from_fn(256, 256, |x, y| image::LumaA([x as u8, y as u8]));
        let mut linear = alpha.clone();
        linear
            .set_color_space(image::metadata::Cicp::SRGB_LINEAR)
            .unwrap();
        let overallocated = image::GrayImage::from_raw(2, 1, vec![13, 89, 211]).unwrap();
        for source in [
            image::DynamicImage::ImageLuma8(gray),
            image::DynamicImage::ImageLumaA8(alpha),
            image::DynamicImage::ImageLumaA8(linear),
            image::DynamicImage::ImageLuma8(overallocated),
        ] {
            let expected = prepare_surface_pixels(decoded_rgba(source.clone()));
            let actual = prepare_image(source);
            assert_eq!(
                (actual.width, actual.height),
                (expected.width, expected.height)
            );
            assert_eq!(actual.pixels, expected.pixels);
        }
    }

#[test] fn admitted_default_color_space() {
    for a in [false,true] {let im=make(17,19,a,true);assert_eq!(im.color_space(),image::metadata::Cicp::SRGB);}
}