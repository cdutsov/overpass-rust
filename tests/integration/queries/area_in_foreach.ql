[out:csv(name,::count;false)];area[boundary=administrative][admin_level=8];foreach->.a{.a out;node[amenity=restaurant](area.a);out count;}
