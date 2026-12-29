"""Queries on the current extract. Keep the sequence stable for recorded answers."""

from random import Random


def queries():
    rng = Random(4378)
    csv = "[out:csv(::id,::type,::otype,::lat,::lon,name,::version,::timestamp,::changeset,::user,::uid,::count)];"
    for i in range(24):
        y, x = rng.choice([(47.141, 9.522), (47.167, 9.51), (47.073, 9.505), (47.21, 9.547)])
        y += rng.uniform(-.002, .002)
        x += rng.uniform(-.002, .002)
        d = rng.uniform(.001, .006)
        box = f"({y},{x},{y+d},{x+d})"
        poly = f'(poly:"{y} {x} {y+d} {x} {y+d} {x+d} {y} {x+d}")'
        around = f"(around:{50+i*3},{y},{x})"
        for fmt in ["", csv]:
            for mode in ["ids", "meta center", "count tags noids", "body count", "skel geom", "body bb"]:
                yield f"{fmt}nwr{box};out {mode} 5;"
        for spatial in [poly, poly + around, around + poly, around]:
            yield f"rel{spatial};out ids;"
        yield f"is_in({y},{x});out ids;"
        for op in ["way_cnt:2-", "way_link:3-", "w:1,-1"]:
            yield f"way[highway]{box};node({op})->.n;way(bn.n:-1);out ids;.n out ids;"
        yield f"node{box}->.a;way{box}->.b;node.a(w.b);out ids;"
        yield f"make p ::geom=poly(lstr(pt({y},{x}),pt({y+d},{x+d}),pt({y+d},{x}),pt({y},{x+d})));out geom;"
        yield f"node{box}[name];convert c k=lat()>{y+d/2} ? -id() : !id();out 5;"
        yield f"(node[name]{box};way[highway]{box};node[amenity]{box};);out ids;"
        yield f'node[name]{box};convert p ::=::, ::id=id(), label=t["name"]+"!";out;'
        yield f'node[~"^addr:"~"."]{box};out ids;'
        yield f'node[name~"^A|^B"]{box};out ids;'
        yield f'way[highway~"^(path|residential)$"]{box};out ids;'
        yield f"node{box}(if:lat()>{y} && lon() < {x+d/2});out count;"
        yield f"area[name](if:id()>{i});out count;"
        yield f'make item a={i}+0.25,b={i}-2,c={i}*7,d={i}/3,e="NaN"<={i};out;'
        for attr in ['k="name"', 'k="name" regv="a" case="ignore" modv="not"',
                     'k="amenity" v="cafe"', 'regk="^addr:" regv="."']:
            yield (f'<osm-script><query type="node"><bbox-query s="{y}" w="{x}" n="{y+d}" e="{x+d}"/>'
                   f'<has-kv {attr}/></query><print mode="ids_only"/></osm-script>')

    # Cross the threshold for merging wide unions with distinct, nonempty sets.
    for n in [1, 63, 64, 65, 123]:
        yield "(" + "".join(f"make p ::id={i};" for i in range(1, n+1)) + ");out ids;"

    for declaration in ["", '<?xml version="1.0"?>\n']:
        for gap in ["\n", "\n\n\n"]:
            for body in ["</osm-script>\n<print/>", '<query type="node"></wrong>', "<print bad/>",
                         '<print mode="&missing;"/>', "&wrong;", "bad text", "<union><print/>",
                         '<query type="node"><id-query ref="1"/>', "<print/>", "</osm-script> <union>",
                         '<print mode="ids_only"/></osm-script>']:
                yield f"{declaration}<osm-script>{gap}{body}"
