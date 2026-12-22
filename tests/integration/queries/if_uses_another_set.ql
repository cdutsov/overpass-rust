[out:csv(::type,::id,name;false)];node[amenity=cinema]->.c;node[amenity=library](if:c.count(nodes)>1);out;node[amenity=library](if:c.count(nodes)>100);out;
