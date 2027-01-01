"""Extract the production NowPlaying implementation and its regression."""
from pathlib import Path
import sys
s=Path(sys.argv[1]).read_text()
i=s.index("struct NowPlaying {")
j=s.index("#[derive(Clone, Copy)]",i)
t=s.index("    #[test]\n    fn mpris_source_uri_is_lazy")
u=s.index("    fn transport_controls()",t)
Path(__file__).with_name("candidate.rs").write_text(s[i:j]+s[t:u])
