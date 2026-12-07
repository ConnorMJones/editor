use std::path::{Path, PathBuf};

use model::latex::synctex::{BP_PER_PT, Fit, SP_PER_PT, SourceLine, parse};

const PT: f32 = SP_PER_PT;

fn sample() -> String {
    let sp = |pt: f32| (pt * PT) as i64;
    let (left, first, second) = (sp(72.0), sp(100.0), sp(114.0));
    format!(
        "SyncTeX Version:1\nInput:1:/p/./main.tex\nInput:2:/p/chapter.tex\nOutput:pdf\nMagnification:1000\nUnit:1\nX Offset:0\nY Offset:0\nContent:\n\
         {{1\n[1,3:{left},{second}:{w},{h},0\n(1,4:{left},{first}:{w},{h},{d}\nx1,4:{left},{first}\nx1,5:{mid},{first}\n)\n(2,9:{left},{second}:{w},{h},{d}\nx2,9:{left},{second}\n)\n]\n}}1\n\
         {{2\n(1,20:{left},{first}:{w},{h},{d}\nx1,20:{left},{first}\n)\n}}2\n",
        w = sp(300.0),
        h = sp(8.0),
        d = sp(2.0),
        mid = sp(200.0),
    )
}

fn bp(pt: f32) -> f32 {
    pt * BP_PER_PT
}

#[test]
fn a_page_point_leads_to_the_source_line_under_it() {
    let synctex = parse(&sample());
    assert_eq!(synctex.pages.len(), 2);
    let at = |page, x: f32, y: f32| synctex.source(page, bp(x), bp(y));
    assert_eq!(
        at(0, 80.0, 99.0),
        Some(SourceLine {
            file: PathBuf::from("/p/main.tex"),
            line: 4
        })
    );
    assert_eq!(
        at(0, 250.0, 99.0).map(|source| source.line),
        Some(5),
        "the nearest word to the left on the same line"
    );
    assert_eq!(
        at(0, 80.0, 113.0).map(|source| source.file),
        Some(PathBuf::from("/p/chapter.tex"))
    );
    assert_eq!(at(1, 80.0, 99.0).map(|source| source.line), Some(20));
}

#[test]
fn a_source_line_leads_to_its_place_on_the_pages() {
    let synctex = parse(&sample());
    let place = synctex.place(Path::new("/p/main.tex"), 20).unwrap();
    assert_eq!((place.page, place.fit), (1, Fit::Exact));
    assert!((place.y - bp(100.0)).abs() < 0.01);
    let near = synctex.place(Path::new("/p/main.tex"), 19).unwrap();
    assert_eq!(
        (near.page, near.fit),
        (1, Fit::Nearest),
        "a line without records goes to the nearest line after it"
    );
    assert_eq!(
        synctex.place(Path::new("/p/chapter.tex"), 9).unwrap().page,
        0
    );
    assert!(synctex.place(Path::new("/p/other.tex"), 1).is_none());
}
