"""Generate four local 3840x2160 PNGs using bounded row-at-a-time encoding."""
import os
import zlib
import struct
from pathlib import Path

p=Path(os.environ["VP"])/"memory-fixtures"
p.mkdir(parents=True,exist_ok=True)
w,h=3840,2160
def chunk(t,b):
    return struct.pack(">I",len(b))+t+b+struct.pack(">I",zlib.crc32(t+b))
for c,ct in [(1,0),(2,4),(3,2),(4,6)]:
    obj=zlib.compressobj(6)
    out=[]
    for y in range(h):
        row=bytes(((x//7)*13+(y//11)*27+i*71+(x%5)*3)&255
                  for x in range(w) for i in range(c))
        out.append(obj.compress(b"\0"+row))
    out.append(obj.flush())
    data=b"".join(out)
    path=p/f"{c}.png"
    path.write_bytes(b"\x89PNG\r\n\x1a\n"
                     +chunk(b"IHDR",struct.pack(">IIBBBBB",w,h,8,ct,0,0,0))
                     +chunk(b"IDAT",data)+chunk(b"IEND",b""))
    print(path.name,path.stat().st_size)
