[out:csv(::type,::id,name;false)];area["ISO3166-1"=LI]->.li;nwr[amenity~"^(library|police|fire_station)$"](area.li);out;
