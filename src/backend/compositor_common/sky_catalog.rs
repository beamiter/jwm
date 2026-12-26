//! Search terms and the anchor of each sky label in equatorial degrees.
//! Constellation anchor points and initial framing adapted from D3-Celestial
//! (Olaf Frohn, BSD-3-Clause, see assets/astronomy/README.md). These are
//! label placements, not boundaries. Serpens has two disconnected figures.

pub(crate) const PREFIX: &str = "jwm-wallpaper:sky:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Destination {
    Constellation(usize),
    DeepSky(usize),
}

pub(crate) fn destination(key: &str) -> Option<Destination> {
    let key = key.strip_prefix(PREFIX)?;
    CONSTELLATIONS
        .iter()
        .position(|row| row.0 == key)
        .map(Destination::Constellation)
        .or_else(|| {
            FIELDS
                .iter()
                .position(|row| row.0 == key)
                .map(Destination::DeepSky)
        })
}

/// Exact identifiers take precedence over partial matches (M1 vs M16,
/// Leo vs Leo Minor). Keep the image library in its original order.
pub(crate) fn exact_key(query: &str) -> Option<String> {
    let query = query.trim();
    if query.is_empty() {
        return None;
    }
    let compact: String = query.split_whitespace().collect();
    let id = CONSTELLATIONS
        .iter()
        .find(|(id, name, zh, ..)| {
            id.eq_ignore_ascii_case(query) || name.eq_ignore_ascii_case(query) || *zh == query
        })
        .map(|row| row.0)
        .or_else(|| {
            FIELDS
                .iter()
                .find(|(_, name, zh, code)| {
                    name.eq_ignore_ascii_case(query)
                        || *zh == query
                        || code.replace(' ', "").eq_ignore_ascii_case(&compact)
                })
                .map(|row| row.0)
        })?;
    Some(format!("{PREFIX}{id}"))
}

// IDs in deep-sky-catalog.json order. Geometry stays in the WCS catalogue.
pub(crate) const FIELDS: [(&str, &str, &str, &str); 12] = [
    ("orion", "Orion Nebula", "猎户座大星云", "M42"),
    ("lagoon", "Lagoon Nebula", "礁湖星云", "M8"),
    ("carina", "Carina Nebula", "船底座星云", "NGC 3372"),
    ("eagle", "Eagle Nebula", "鹰状星云", "M16"),
    ("andromeda", "Andromeda Galaxy", "仙女座星系", "M31"),
    ("triangulum", "Triangulum Galaxy", "三角座星系", "M33"),
    ("rosette", "Rosette Nebula", "玫瑰星云", "NGC 2237"),
    ("veil", "Veil Nebula", "面纱星云", "NGC 6960"),
    ("crab", "Crab Nebula", "蟹状星云", "M1"),
    ("helix", "Helix Nebula", "螺旋星云", "NGC 7293"),
    ("horsehead", "Horsehead Nebula", "马头星云", "Barnard 33"),
    ("bubble", "Bubble Nebula", "气泡星云", "NGC 7635"),
];

// Key, Latin name, Chinese name, label [RA, Dec], view [RA, Dec], prominence.
pub(crate) type Figure = (
    &'static str,
    &'static str,
    &'static str,
    [f64; 2],
    [f64; 2],
    u8,
);
#[rustfmt::skip]
pub(crate) const CONSTELLATIONS: [Figure; 89] = [
    ("And", "Andromeda", "仙女座", [0.75, 43.0], [10.0, 37.0], 1),
    ("Ant", "Antlia", "唧筒座", [156.0, -36.0], [154.1067, -32.4836], 3),
    ("Aps", "Apus", "天燕座", [240.0, -74.0], [242.0, -75.0], 3),
    ("Aqr", "Aquarius", "宝瓶座", [337.5, -5.0], [335.0, -11.0], 2),
    ("Aql", "Aquila", "天鹰座", [291.0, 8.0], [295.0054, 3.4109], 1),
    ("Ara", "Ara", "天坛座", [258.0, -56.0], [260.6214, -56.5883], 3),
    ("Ari", "Aries", "白羊座", [42.0, 22.0], [39.5412, 20.7923], 1),
    ("Aur", "Auriga", "御夫座", [82.5, 37.0], [91.0, 42.0], 1),
    ("Boo", "Boötes", "牧夫座", [223.5, 35.0], [220.0, 31.0], 1),
    ("Cae", "Caelum", "雕具座", [73.5, -42.0], [70.5687, -37.8817], 3),
    ("Cam", "Camelopardalis", "鹿豹座", [84.0, 72.0], [80.0, 70.0], 2),
    ("Cnc", "Cancer", "巨蟹座", [128.25, 27.0], [129.7392, 19.8058], 2),
    ("CVn", "Canes Venatici", "猎犬座", [192.0, 43.0], [196.7402, 40.1018], 2),
    ("CMa", "Canis Major", "大犬座", [97.5, -26.0], [102.4362, -22.1403], 1),
    ("CMi", "Canis Minor", "小犬座", [109.5, 5.0], [114.7929, 6.4272], 2),
    ("Cap", "Capricornus", "摩羯座", [315.0, -22.0], [315.732, -18.0232], 2),
    ("Car", "Carina", "船底座", [144.0, -66.0], [130.4248, -63.2193], 1),
    ("Cas", "Cassiopeia", "仙后座", [354.0, 55.5], [19.7889, 62.184], 1),
    ("Cen", "Centaurus", "半人马座", [199.5, -40.0], [196.0, -47.0], 1),
    ("Cep", "Cepheus", "仙王座", [337.5, 71.0], [342.0, 73.0], 2),
    ("Cet", "Cetus", "鲸鱼座", [28.5, -5.0], [25.0, -7.0], 1),
    ("Cha", "Chamaeleon", "蝘蜓座", [189.0, -81.0], [160.0, -79.0], 3),
    ("Cir", "Circinus", "圆规座", [217.5, -67.0], [218.635, -63.0304], 3),
    ("Col", "Columba", "天鸽座", [85.5, -39.0], [87.9392, -35.0944], 3),
    ("Com", "Coma Berenices", "后发座", [193.5, 24.0], [191.8167, 23.3057], 3),
    ("CrA", "Corona Australis", "南冕座", [282.0, -40.0], [279.6976, -41.1475], 3),
    ("CrB", "Corona Borealis", "北冕座", [238.5, 32.0], [237.6479, 32.6249], 2),
    ("Crv", "Corvus", "乌鸦座", [186.0, -19.5], [186.6291, -18.4366], 3),
    ("Crt", "Crater", "巨爵座", [174.75, -15.0], [170.9371, -15.929], 3),
    ("Cru", "Crux", "南十字座", [193.5, -62.0], [186.7479, -60.1864], 2),
    ("Cyg", "Cygnus", "天鹅座", [307.5, 50.0], [308.8196, 44.5451], 1),
    ("Del", "Delphinus", "海豚座", [309.0, 6.0], [310.4037, 11.671], 3),
    ("Dor", "Dorado", "剑鱼座", [76.5, -64.0], [78.628, -59.3871], 3),
    ("Dra", "Draco", "天龙座", [268.5, 64.0], [227.1607, 67.0066], 2),
    ("Equ", "Equuleus", "小马座", [320.25, 11.5], [317.8145, 7.7582], 3),
    ("Eri", "Eridanus", "波江座", [52.5, -18.0], [50.0, -28.0], 1),
    ("For", "Fornax", "天炉座", [40.5, -28.0], [41.9698, -31.6346], 3),
    ("Gem", "Gemini", "双子座", [107.25, 23.5], [106.0592, 22.6002], 1),
    ("Gru", "Grus", "天鹤座", [342.0, -41.5], [336.8483, -46.3518], 3),
    ("Her", "Hercules", "武仙座", [253.5, 35.0], [261.0, 27.0], 2),
    ("Hor", "Horologium", "时钟座", [51.0, -52.0], [49.1394, -53.3363], 3),
    ("Hya", "Hydra", "长蛇座", [150.0, -22.0], [174.0, -14.0], 2),
    ("Hyi", "Hydrus", "水蛇座", [34.5, -72.0], [35.1637, -69.9564], 3),
    ("Ind", "Indus", "印第安座", [318.0, -55.5], [320.0, -63.0], 3),
    ("Lac", "Lacerta", "蝎虎座", [342.0, 47.0], [336.921, 46.0418], 3),
    ("Leo", "Leo", "狮子座", [159.0, 15.0], [160.0, 13.0], 1),
    ("LMi", "Leo Minor", "小狮座", [157.5, 30.0], [153.6801, 32.1346], 3),
    ("Lep", "Lepus", "天兔座", [88.5, -25.0], [83.4875, -19.0463], 3),
    ("Lib", "Libra", "天秤座", [231.0, -26.0], [227.9901, -15.2346], 2),
    ("Lup", "Lupus", "豺狼座", [228.75, -35.0], [228.3015, -42.7089], 3),
    ("Lyn", "Lynx", "天猫座", [121.5, 49.0], [119.8833, 47.4666], 3),
    ("Lyr", "Lyra", "天琴座", [279.0, 30.0], [282.7933, 36.6893], 2),
    ("Men", "Mensa", "山案座", [82.5, -80.0], [81.2238, -77.5041], 3),
    ("Mic", "Microscopium", "显微镜座", [316.5, -37.0], [314.4701, -36.2748], 3),
    ("Mon", "Monoceros", "麒麟座", [114.75, -6.0], [105.0, 0.0], 2),
    ("Mus", "Musca", "苍蝇座", [195.0, -73.0], [188.8192, -70.161], 3),
    ("Nor", "Norma", "矩尺座", [243.0, -52.0], [238.5457, -51.3515], 3),
    ("Oct", "Octans", "南极座", [300.0, -80.0], [330.0, -83.0], 3),
    ("Oph", "Ophiuchus", "蛇夫座", [258.0, 3.0], [261.0, -7.0], 2),
    ("Ori", "Orion", "猎户座", [84.0, 13.0], [83.0, 6.0], 1),
    ("Pav", "Pavo", "孔雀座", [297.0, -62.0], [294.1765, -65.7815], 2),
    ("Peg", "Pegasus", "飞马座", [334.5, 16.0], [341.0, 19.0], 1),
    ("Per", "Perseus", "英仙座", [66.0, 45.0], [47.6241, 45.0132], 1),
    ("Phe", "Phoenix", "凤凰座", [16.5, -43.0], [13.9784, -48.5762], 2),
    ("Pic", "Pictor", "绘架座", [82.5, -50.0], [85.6144, -53.4741], 3),
    ("Psc", "Pisces", "双鱼座", [19.5, 15.0], [7.0, 14.0], 2),
    ("PsA", "Piscis Austrinus", "南鱼座", [333.0, -29.0], [334.2676, -30.6422], 2),
    ("Pup", "Puppis", "船尾座", [111.0, -46.0], [109.0, -31.0], 2),
    ("Pyx", "Pyxis", "罗盘座", [132.0, -24.0], [134.2911, -27.3516], 3),
    ("Ret", "Reticulum", "网罟座", [55.5, -61.0], [58.8186, -59.9975], 3),
    ("Sge", "Sagitta", "天箭座", [291.0, 18.0], [294.763, 18.8614], 3),
    ("Sgr", "Sagittarius", "人马座", [292.5, -34.0], [286.4847, -28.4769], 1),
    ("Sco", "Scorpius", "天蝎座", [249.0, -38.0], [254.0, -32.0], 1),
    ("Scl", "Sculptor", "玉夫座", [1.5, -33.0], [6.5699, -32.0884], 3),
    ("Sct", "Scutum", "盾牌座", [282.0, -12.5], [280.0964, -9.8886], 3),
    ("Ser1", "Serpens Caput", "巨蛇座头部", [232.5, 5.0], [232.5, 5.0], 3),
    ("Ser2", "Serpens Cauda", "巨蛇座尾部", [280.5, 3.0], [280.5, 3.0], 3),
    ("Sex", "Sextans", "六分仪座", [157.5, -7.0], [154.0731, -2.6147], 3),
    ("Tau", "Taurus", "金牛座", [54.0, 15.0], [70.0, 15.0], 1),
    ("Tel", "Telescopium", "望远镜座", [277.5, -54.0], [289.8839, -51.0369], 3),
    ("Tri", "Triangulum", "三角座", [27.0, 34.0], [32.7664, 31.4761], 3),
    ("TrA", "Triangulum Australe", "南三角座", [240.0, -67.5], [241.2372, -65.388], 2),
    ("Tuc", "Tucana", "杜鹃座", [348.0, -64.0], [356.66, -65.83], 3),
    ("UMa", "Ursa Major", "大熊座", [165.0, 48.0], [169.6902, 50.7212], 1),
    ("UMi", "Ursa Minor", "小熊座", [226.5, 68.0], [220.0, 78.0], 2),
    ("Vel", "Vela", "船帆座", [143.25, -46.0], [143.6591, -47.1672], 2),
    ("Vir", "Virgo", "室女座", [199.5, -4.0], [202.0, -4.0], 1),
    ("Vol", "Volans", "飞鱼座", [111.0, -73.0], [116.9327, -69.8012], 3),
    ("Vul", "Vulpecula", "狐狸座", [295.5, 21.0], [303.4696, 24.4427], 3),
];
