use model::latex::{InstallError, TexName};
use typeset::latex::catalogue::{
    Action, Catalogue, Category, Contents, FormatMode, Listed, MapKind, Placement,
};

const EXCERPT: &str = include_str!("../fixtures/latex/excerpt.tlpdb");

fn name(text: &str) -> TexName {
    TexName::new(text).expect("a valid name")
}

#[test]
fn reads_packages_and_the_release() {
    let catalogue = Catalogue::parse(EXCERPT).expect("the excerpt parses");
    assert_eq!(catalogue.release, 2026);
    let geometry = catalogue.package(catalogue.named("geometry").expect("geometry is listed"));
    assert_eq!(geometry.category, Category::Package);
    assert_eq!(geometry.placement, Placement::Relocated);
    match geometry.contents {
        Contents::Archive(archive) => assert_eq!(archive.size, 8992),
        Contents::Nothing => panic!("geometry has an archive"),
    }
    let depends: Vec<&str> = (geometry.depends.iter())
        .map(|id| &*catalogue.package(*id).name)
        .collect();
    assert_eq!(depends, ["graphics", "iftex"]);
}

#[test]
fn platform_dependencies_resolve_to_this_platform() {
    let catalogue = Catalogue::parse(EXCERPT).expect("the excerpt parses");
    let pdftex = catalogue.package(catalogue.named("pdftex").expect("pdftex is listed"));
    let platform: Vec<&str> = (pdftex.depends.iter())
        .map(|id| &*catalogue.package(*id).name)
        .filter(|name| name.starts_with("pdftex."))
        .collect();
    match typeset::latex::catalogue::PLATFORM {
        Some(platform_name) => assert_eq!(platform, [format!("pdftex.{platform_name}")]),
        None => assert!(platform.is_empty()),
    }
}

#[test]
fn reads_formats_maps_and_hyphenation() {
    let catalogue = Catalogue::parse(EXCERPT).expect("the excerpt parses");
    let actions = |package: &str| &catalogue.package(catalogue.named(package).unwrap()).actions;
    let pdflatex = actions("latex-bin").iter().find_map(|action| match action {
        Action::Format(recipe) if recipe.name == name("pdflatex") => Some(recipe),
        Action::Format(_) | Action::Map(..) | Action::Hyphen(_) => None,
    });
    let pdflatex = pdflatex.expect("latex-bin builds pdflatex");
    assert_eq!(pdflatex.program, name("pdftex"));
    assert_eq!(
        &*pdflatex.options,
        "-translate-file=cp227.tcx *pdflatex.ini"
    );
    assert_eq!(pdflatex.patterns, [name("language.dat")]);
    assert_eq!(pdflatex.mode, FormatMode::Enabled);
    assert!(actions("amsfonts").contains(&Action::Map(MapKind::Map, name("euler.map"))));
    assert!(actions("amsfonts").contains(&Action::Map(MapKind::Mixed, name("cm.map"))));
    let german = actions("hyphen-german")
        .iter()
        .find_map(|action| match action {
            Action::Hyphen(hyphen) if hyphen.name == name("german") => Some(hyphen),
            Action::Format(_) | Action::Map(..) | Action::Hyphen(_) => None,
        });
    let german = german.expect("hyphen-german adds german");
    assert_eq!((german.left, german.right), (2, 2));
    assert_eq!(german.file, name("loadhyph-de-1901.tex"));
    assert_eq!(german.patterns, Listed::Named(name("hyph-de-1901.pat.txt")));
    assert_eq!(german.exceptions, Listed::Empty);
}

#[test]
fn files_lead_to_their_package_and_closures_follow_dependencies() {
    let catalogue = Catalogue::parse(EXCERPT).expect("the excerpt parses");
    let geometry = catalogue.named("geometry").unwrap();
    assert_eq!(catalogue.provider(&name("geometry.sty")), Some(geometry));
    assert_eq!(catalogue.provider(&name("no-such-file.sty")), None);
    let closure: Vec<&str> = (catalogue.closure(&[geometry]).into_iter())
        .map(|id| &*catalogue.package(id).name)
        .collect();
    assert!(closure.contains(&"graphics") && closure.contains(&"iftex"));
    assert!(closure.contains(&"geometry"));
}

#[test]
fn malformed_catalogues_fail_with_their_line() {
    let line = |text: &str| match Catalogue::parse(text) {
        Err(InstallError::Catalogue { line, .. }) => line,
        Err(other) => panic!("unexpected error {other}"),
        Ok(_) => panic!("{text:?} parsed"),
    };
    let config = "name 00texlive.config\ncategory TLCore\ndepend release/2026\n\n";
    assert_eq!(
        line(&format!("{config}name a\ncategory Package\nfrobnicate 1\n")),
        7
    );
    assert_eq!(
        line(&format!(
            "{config}name a\ncategory Package\ndepend missing\n"
        )),
        7
    );
    assert_eq!(line(&format!("{config}name a\ncontainerchecksum abc\n")), 6);
    assert_eq!(line(&format!("{config}name a\ncategory Pakage\n")), 6);
}

#[test]
fn font_maps_follow_updmap() {
    use std::collections::BTreeMap;
    use typeset::latex::setup::pdftex_map;
    let files: BTreeMap<&str, &str> = BTreeMap::from([
        (
            "ps2pk35.map",
            "% base\nptmr8r Times-Roman \"TeXBase1Encoding ReEncodeFont\" <8r.enc <utmr8a.pfb\nphvr8r Helvetica <uhvr8a.pfb\n",
        ),
        ("dvips35.map", "ptmr8r Times-Roman\n"),
        ("pdftex35.map", ""),
        (
            "mixed.map",
            "cmr10 CMR10 <cmr10.pfb\nphvr8r Override <x.pfb\n",
        ),
        (
            "plain.map",
            "zz Z \"0.2 SlantFont\"\nyy Y <y.pfb PaintType\n\nzz Z \"0.2 SlantFont\"\n",
        ),
    ]);
    let kinds = BTreeMap::from([
        (name("mixed.map"), MapKind::Mixed),
        (name("plain.map"), MapKind::Map),
    ]);
    let mut read = |map: &TexName| files.get(map.as_str()).map(|text| text.to_string());
    assert_eq!(
        pdftex_map(&kinds, &mut read),
        "phvr8r Helvetica <uhvr8a.pfb\n\
         ptmr8r Times-Roman \" TeXBase1Encoding ReEncodeFont \" <8r.enc <utmr8a.pfb\n\
         cmr10 CMR10 <cmr10.pfb\n\
         phvr8r Override <x.pfb\n\
         zz Z \" 0.2 SlantFont \" \n"
    );
}

#[test]
fn language_files_list_installed_hyphenation() {
    use typeset::latex::setup::{Heads, languages};
    let catalogue = Catalogue::parse(EXCERPT).expect("the excerpt parses");
    let german = catalogue.named("hyphen-german").unwrap();
    let files = languages(
        &catalogue,
        &[german],
        Heads {
            dat: "D\n",
            def: "F\n",
            lua: "L\n",
        },
    );
    assert!(
        files
            .dat
            .starts_with("% Generated by edt\nD\n% from hyphen-german:\n")
    );
    assert!(files.dat.contains("\ngerman loadhyph-de-1901.tex\n"));
    assert!(files.def.starts_with(
        "F\n% from hyphen-german:\n\\addlanguage{german}{loadhyph-de-1901.tex}{}{2}{2}\n"
    ));
    assert!(files.def.ends_with(
        "\\uselanguage {USenglish}             %%% This MUST be the last line of the file.\n"
    ));
    assert!(files.lua.contains(
        "\t['german'] = {\n\t\tloader = 'loadhyph-de-1901.tex',\n\t\tlefthyphenmin = 2,\n\t\trighthyphenmin = 2,\n\t\tsynonyms = {  },\n\t\tpatterns = 'hyph-de-1901.pat.txt',\n\t\thyphenation = '',\n\t},\n"
    ));
    assert!(files.lua.ends_with("}\n"));
}

#[test]
fn file_index_lists_every_folder() {
    use typeset::latex::setup::{INDEX_HEAD, file_index};
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("tex/latex")).unwrap();
    std::fs::write(dir.path().join("tex/latex/a.sty"), "").unwrap();
    std::fs::write(dir.path().join("b.cnf"), "").unwrap();
    assert_eq!(
        file_index(dir.path()).unwrap(),
        format!("{INDEX_HEAD}\n./:\nb.cnf\ntex\n\n./tex/:\nlatex\n\n./tex/latex/:\na.sty\n")
    );
}

mod hooks {
    use std::path::Path;

    use model::latex::{TexName, Wanted};
    use model::typeset::{LineColumn, Origin, SourceFile, WarningKind};
    use typeset::latex::hooks::read;

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("chapters")).unwrap();
        std::fs::write(dir.path().join("main.tex"), "").unwrap();
        std::fs::write(dir.path().join("chapters/one.tex"), "").unwrap();
        dir
    }

    fn at(root: &Path, file: &str, line: usize) -> Origin {
        let place = LineColumn {
            line: line - 1,
            column: 0,
        };
        Origin::Span {
            file: SourceFile::Project(root.join(file)),
            start: place,
            end: place,
        }
    }

    #[test]
    fn warnings_errors_and_overfull_boxes_carry_their_file_and_line() {
        let dir = project();
        let report = read(
            include_str!("../fixtures/latex/main.out"),
            dir.path(),
            Path::new("/TREE"),
        );
        let errors: Vec<_> = report
            .errors
            .iter()
            .map(|d| (&d.origin, d.message.as_str()))
            .collect();
        assert_eq!(
            errors,
            [(
                &at(dir.path(), "chapters/one.tex", 3),
                "Undefined control sequence."
            )]
        );
        let warnings: Vec<_> = (report.warnings.iter())
            .map(|w| (w.kind, &w.diagnostic.origin, w.diagnostic.message.as_str()))
            .collect();
        assert_eq!(
            warnings,
            [
                (
                    WarningKind::References,
                    &at(dir.path(), "main.tex", 3),
                    "LaTeX Warning: Reference `missing' on page 1 undefined"
                ),
                (
                    WarningKind::References,
                    &at(dir.path(), "main.tex", 3),
                    "LaTeX Warning: Citation `nobody' on page 1 undefined"
                ),
                (
                    WarningKind::References,
                    &at(dir.path(), "main.tex", 6),
                    "LaTeX Warning: There were undefined references"
                ),
                (
                    WarningKind::Layout,
                    &at(dir.path(), "main.tex", 5),
                    "Overfull \\hbox (182.76158pt too wide) detected at line 5"
                ),
            ],
            "warnings come most severe first, layout last"
        );
        assert!(report.wanted.is_empty());
    }

    #[test]
    fn package_warnings_and_underfull_boxes_get_their_kinds() {
        let dir = project();
        let output = "edt|open|main.tex|0|\nedt|warning|main.tex|4|Package hyperref Warning: Token not allowed\nUnderfull \\hbox (badness 10000) in paragraph at lines 7--9\nedt|warning|main.tex|9|LaTeX Warning: Label(s) may have changed. Rerun to get cross-references right\n";
        let report = read(output, dir.path(), Path::new("/TREE"));
        let kinds: Vec<WarningKind> = report.warnings.iter().map(|w| w.kind).collect();
        assert_eq!(
            kinds,
            [
                WarningKind::References,
                WarningKind::General,
                WarningKind::Layout
            ]
        );
    }

    #[test]
    fn missing_packages_languages_and_fonts_become_wanted() {
        let dir = project();
        let wanted = |text: &str| read(text, dir.path(), Path::new("/TREE")).wanted;
        let name = |text: &str| TexName::new(text).unwrap();
        assert_eq!(
            wanted(include_str!("../fixtures/latex/missing.out")),
            [Wanted::File(name("nosuchpackage.sty"))]
        );
        assert_eq!(
            wanted(include_str!("../fixtures/latex/babel.out")),
            [Wanted::Language(name("ngerman"))]
        );
        assert_eq!(
            wanted(include_str!("../fixtures/latex/font.out")),
            [Wanted::Metric(name("nosuchfont"))]
        );
        assert_eq!(
            wanted("!pdfTeX error: /bin/pdftex (file ptmb8r): Font ptmb8r at 540 not found\n"),
            [Wanted::Mapped(name("ptmb8r"))]
        );
    }
}
