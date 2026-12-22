[out:json];way(id:10,11);convert w ::id=id(),length=length(),lon=lon();out;way(11);make h ::geom=hull(gcat(geom()));out geom;way(11);make p ::geom=poly(gcat(geom()));out geom;
