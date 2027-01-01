"""Extract production scalar/SSE2 dispatch and regression without GTK."""
from pathlib import Path
import sys
s=Path(sys.argv[1]).read_text()
start=s.index("fn premultiply_cairo_scalar(")
end=s.index("pub(crate) fn prepare_surface_pixels(",start)
t=s.index("    #[test]\n    fn cairo_premultiply_matches")
u=None
# Unit body is followed by the next test/import; identify its final brace.
level=0
opened=False
for i,ch in enumerate(s[t:],t):
    if ch=="{": level+=1; opened=True
    elif ch=="}":
        level-=1
        if opened and level==0:
            u=i+1;break
assert u is not None
Path(__file__).with_name("candidate.rs").write_text(s[start:end]+"\n#[cfg(test)]\nmod tests {\n"+s[t:u]+"\n}\n")
