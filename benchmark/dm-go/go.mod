module dmbench

go 1.21

require dm v0.0.0

require (
	github.com/golang/snappy v0.0.1 // indirect
	github.com/jinzhu/gorm v1.9.16 // indirect
	github.com/jinzhu/inflection v1.0.0 // indirect
	github.com/jinzhu/now v1.1.5 // indirect
	golang.org/x/text v0.20.0 // indirect
	gorm.io/gorm v1.31.2 // indirect
)

replace dm => /tmp/go-dm-fixed
