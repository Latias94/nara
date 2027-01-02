fn tiled() -> serde_json::Value {
    json!({"orientation":"orthogonal","width":2,"height":1,"tilewidth":8,"tileheight":8,
        "tilesets":[{"firstgid":1,"name":"ground","tilewidth":8,"tileheight":8,"columns":2,"tilecount":2,"margin":1,"spacing":1,"image":"ground.png","imagewidth":19,"imageheight":10}],
        "layers":[{"name":"land","type":"tilelayer","data":[0xf0000002_u32,0],"properties":[{"name":"solid","type":"bool","value":true}]},
        {"name":"spawns","type":"objectgroup","objects":[{"id":5,"name":"enemy","x":8,"y":4,"gid":0x40000001_u32,
            "properties":[{"name":"hp","type":"int","value":20},{"name":"title","type":"string","value":"boss"}]}]}]})
}

fn ldtk() -> serde_json::Value {
    json!({"defs":{"tilesets":[{"identifier":"Field","uid":4,"tileGridSize":8,"pxWid":16,"pxHei":8,"relPath":"field.png"}]},
    "levels":[{"identifier":"Start","pxWid":16,"pxHei":8,"worldX":-16,"worldY":8,"layerInstances":[
        {"__identifier":"Base","__type":"Tiles","__tilesetDefUid":4,"__gridSize":8,"gridTiles":[{"px":[0,0],"src":[8,0],"t":1,"f":3}]},
        {"__identifier":"Edge","__type":"AutoLayer","__tilesetDefUid":4,"__gridSize":8,"autoLayerTiles":[{"px":[8,0],"t":0,"f":1}]},
        {"__identifier":"Solid","__type":"IntGrid","__tilesetDefUid":4,"__gridSize":8,"intGridCsv":[0,1],"autoLayerTiles":[{"px":[8,0],"t":0,"f":2}]},
        {"__identifier":"Actors","__type":"Entities","__gridSize":8,"entityInstances":[{"__identifier":"Player","px":[3,4],"fieldInstances":[{"__identifier":"speed","__type":"Int","__value":9}]}]}]}]})
}
