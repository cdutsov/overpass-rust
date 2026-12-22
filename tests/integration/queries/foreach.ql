[out:csv(::type,::id,name,::count;false)];way[highway=primary][name~"Kreisel$"]->.w;foreach.w->.x{.x out;node(w.x);out count;}
