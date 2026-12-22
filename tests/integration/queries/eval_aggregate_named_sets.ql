[out:json];node[amenity=cafe]->.c;way[amenity=parking]->.p;make s cafes=c.count(nodes),parking=p.count(ways),total=c.count(nodes)+p.count(ways),none=x.count(nwr);out;
