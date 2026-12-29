//! Audio track language tags, as containers write them, to BCP 47.

/// ISO 639-2 codes (both the bibliographic and the terminological one
/// where they differ) for every language that has a two-letter code, as
/// "xxx=yy". BCP 47 — what dc:language carries — requires the two-letter
/// form where one exists; MP4 and Matroska store the three-letter one.
const ISO_639: &str = "\
    aar=aa abk=ab afr=af aka=ak alb=sq sqi=sq amh=am ara=ar arg=an arm=hy hye=hy asm=as \
    ava=av ave=ae aym=ay aze=az bak=ba bam=bm baq=eu eus=eu bel=be ben=bn bis=bi bod=bo \
    tib=bo bos=bs bre=br bul=bg bur=my mya=my cat=ca ces=cs cze=cs cha=ch che=ce chi=zh \
    zho=zh chu=cu chv=cv cor=kw cos=co cre=cr cym=cy wel=cy dan=da deu=de ger=de div=dv \
    dut=nl nld=nl dzo=dz ell=el gre=el eng=en epo=eo est=et ewe=ee fao=fo fas=fa per=fa \
    fij=fj fin=fi fra=fr fre=fr fry=fy ful=ff geo=ka kat=ka gla=gd gle=ga glg=gl glv=gv \
    grn=gn guj=gu hat=ht hau=ha heb=he her=hz hin=hi hmo=ho hrv=hr hun=hu ibo=ig ice=is \
    isl=is ido=io iii=ii iku=iu ile=ie ina=ia ind=id ipk=ik ita=it jav=jv jpn=ja kal=kl \
    kan=kn kas=ks kau=kr kaz=kk khm=km kik=ki kin=rw kir=ky kom=kv kon=kg kor=ko kua=kj \
    kur=ku lao=lo lat=la lav=lv lim=li lin=ln lit=lt ltz=lb lub=lu lug=lg mac=mk mkd=mk \
    mah=mh mal=ml mao=mi mri=mi mar=mr may=ms msa=ms mlg=mg mlt=mt mon=mn nau=na nav=nv \
    nbl=nr nde=nd ndo=ng nep=ne nno=nn nob=nb nor=no nya=ny oci=oc oji=oj ori=or orm=om \
    oss=os pan=pa pli=pi pol=pl por=pt pus=ps que=qu roh=rm ron=ro rum=ro run=rn rus=ru \
    sag=sg san=sa sin=si slk=sk slo=sk slv=sl sme=se smo=sm sna=sn snd=sd som=so sot=st \
    spa=es srd=sc srp=sr ssw=ss sun=su swa=sw swe=sv tah=ty tam=ta tat=tt tel=te tgk=tg \
    tgl=tl tha=th tir=ti ton=to tsn=tn tso=ts tuk=tk tur=tr twi=tw uig=ug ukr=uk urd=ur \
    uzb=uz ven=ve vie=vi vol=vo wln=wa wol=wo xho=xh yid=yi yor=yo zha=za zul=zu";

/// A container's language tag as BCP 47: "eng" -> "en", "por-BR" ->
/// "pt-BR", "en" and "haw" as they are. None for "und" and its kin (no
/// linguistic content, multiple, uncoded), and for anything that is not
/// shaped like a language tag.
pub fn bcp47(tag: &str) -> Option<String> {
    let tag = tag.trim();
    let (primary, rest) = match tag.split_once('-') {
        Some((p, r)) => (p, Some(r)),
        None => (tag, None),
    };
    let primary = primary.to_ascii_lowercase();
    if !(2..=3).contains(&primary.len())
        || !primary.bytes().all(|b| b.is_ascii_lowercase())
        || matches!(primary.as_str(), "und" | "zxx" | "mul" | "mis")
    {
        return None;
    }
    let short = ISO_639
        .split_whitespace()
        .filter_map(|pair| pair.split_once('='))
        .find_map(|(three, two)| (three == primary).then_some(two))
        .unwrap_or(&primary);
    match rest {
        None => Some(short.to_string()),
        Some(r) if r.len() <= 16 && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') => {
            Some(format!("{short}-{r}"))
        }
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_tags_become_bcp47() {
        assert_eq!(bcp47("eng").as_deref(), Some("en"));
        assert_eq!(bcp47("fre"), bcp47("fra"));
        assert_eq!(bcp47("JPN").as_deref(), Some("ja"));
        assert_eq!(bcp47("en").as_deref(), Some("en"));
        assert_eq!(bcp47("por-BR").as_deref(), Some("pt-BR"));
        // No two-letter code exists: the three-letter one is the tag.
        assert_eq!(bcp47("haw").as_deref(), Some("haw"));
        for none in ["", "und", "zxx", "mul", "English", "e<", "en-\"x"] {
            assert_eq!(bcp47(none), None, "{none:?}");
        }
    }

    #[test]
    fn the_table_is_well_formed() {
        for pair in ISO_639.split_whitespace() {
            let (three, two) = pair.split_once('=').expect(pair);
            assert!(three.len() == 3 && two.len() == 2, "{pair}");
        }
    }
}
