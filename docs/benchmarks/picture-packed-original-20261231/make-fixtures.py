import struct,zlib,pathlib
d=pathlib.Path('/tmp/jwm-packed-fixtures');d.mkdir(exist_ok=True)
def chunk(name, data):
 return struct.pack('>I',len(data))+name+data+struct.pack('>I',zlib.crc32(name+data))
for w,h in [(3840,2160),(1024,8192),(1920,1080),(127,8192)]:
 for layout,code,c in [('g',0,1),('a',4,2),('r',2,3),('rgba',6,4)]:
  # Distinct row/column/channel values and alpha. Deliberate hidden color at alpha zero.
  rows=[bytes((x//11*17 + y//7*29 + i*47)%256 for x in range(w) for i in range(c)) for y in range(128)]
  z=zlib.compressobj(6)
  data=b''.join(z.compress(b'\x00'+rows[y%128]) for y in range(h))+z.flush()
  p=d/f'{w}x{h}-{layout}.png'
  p.write_bytes(b'\x89PNG\r\n\x1a\n'+chunk(b'IHDR',struct.pack('>IIBBBBB',w,h,8,code,0,0,0))+chunk(b'IDAT',data)+chunk(b'IEND',b''))
  assert p.stat().st_size<8*1024*1024
