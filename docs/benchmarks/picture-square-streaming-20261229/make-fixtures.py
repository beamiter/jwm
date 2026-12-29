import struct,zlib,pathlib,sys
d=pathlib.Path(sys.argv[1]);d.mkdir(exist_ok=False)
w,h=map(int,sys.argv[2:4])
def chunk(k,data):
 return struct.pack('>I',len(data))+k+data+struct.pack('>I',zlib.crc32(k+data)&0xffffffff)
for channels,color in [(1,0),(2,4),(3,2),(4,6)]:
 rows=[]
 for y in range(256):
  rows.append(bytes([0])+bytes(((x//7)*13+(y//11)*27+c*71+(x%5)*3)&255 for x in range(w) for c in range(channels)))
 z=zlib.compressobj(3)
 parts=[z.compress(rows[y%256]) for y in range(h)]
 compressed=b''.join(parts)+z.flush()
 data=b'\x89PNG\r\n\x1a\n'+chunk(b'IHDR',struct.pack('>IIBBBBB',w,h,8,color,0,0,0))+chunk(b'IDAT',compressed)+chunk(b'IEND',b'')
 p=d/f'{channels}.png';p.write_bytes(data)
 assert len(data)<=8*1024*1024 and w*h<=8_388_608
 print(p,len(data))
