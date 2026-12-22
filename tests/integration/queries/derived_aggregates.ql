[out:json];node[amenity=pharmacy];convert p ::id=id(),lat=lat();make s n=count(deriveds),low=min(t["lat"]),types=set(type()),geometry=set(is_closed());out;
