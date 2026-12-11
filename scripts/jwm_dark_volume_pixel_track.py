from statistics import median

def consecutive(values):
    runs = []
    for x in values:
        if not runs or x != runs[-1][-1] + 1:
            runs.append([x])
        else:
            runs[-1].append(x)
    return max(runs, key=len, default=[])

def measure_volume_track(image, band):
    px = image.convert("RGB").load()
    height = image.height
    y = (band[0] + band[1]) // 2
    assert 4 <= y < height-4
    observations = []
    for scan in (y-1, y, y+1):
        cells = [(x, px[x,scan]) for x in range(340,600)]
        fill = consecutive(x for x,(r,g,b) in cells if 25<=r<=60 and 95<=g<=122 and 195<=b<=229)
        empty = consecutive(x for x,(r,g,b) in cells if 55<=r<=99 and 94<=g<=125 and 142<=b<=176)
        if len(fill)<45 or len(empty)<45 or not 175<=empty[-1]-fill[0]<=260:
            continue
        crop = range(fill[-1]+1,empty[0])
        grip = consecutive(x for x in crop if px[x,scan][1]<79 and px[x,scan][2]<113)
        if not 4<=len(grip)<=18:
            continue
        observations.append((fill[0],empty[-1],(grip[0]+grip[-1])/2,len(grip)))
    if len(observations)<2:
        raise ValueError("no stable rail geometry in expected fixture band")
    return {"start":median(x[0] for x in observations),"end":median(x[1] for x in observations),
            "grip_center":median(x[2] for x in observations),"grip_dark_width":median(x[3] for x in observations),"y":y}
